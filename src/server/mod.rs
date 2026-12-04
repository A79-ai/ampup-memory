//! `memstore serve`: a long-lived read service. Keeps the store's caches and the Lance index
//! warm, and answers `/search` in the Snowflake service-function protocol
//! (`{"data": [[row, query, k?], ...]}` in, `{"data": [[row, hits], ...]}` out), which plain
//! HTTP clients can use too.

use crate::browse::StoreBrowse as _;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::REMEMBER_SOURCE;
use crate::people::directory::{Event, SignIn};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};

use sha2::Digest;

use crate::people::team;
use crate::{Episode, MAIN, Principal, Scope, Session, Store, platform, query, search};
use crate::{audit, auth, metrics};
use reads::Reads;

mod advice_calls;
mod agent_run;
mod cards;
pub mod cell;
pub mod compaction;
mod conflict_ops;
mod decision_ops;
mod dream_jobs;
mod dream_review;
mod episode_page;
mod fact_retract;
mod file_keys;
mod governance;
mod held;
mod held_check;
mod home;
mod home_readers;
mod index_notes;
mod join;
mod learn;
mod lobby;
pub mod maintenance;
mod purpose;
pub mod ratelimit;
mod reads;
mod reports;
pub(crate) use reports::standalone;
mod routing;
mod signin;
pub mod studio;
mod tenants;
mod unsubscribe;
mod upload;
mod write_budget;
pub mod writer;

/// Rebuild the catalog this often (`AMPUP_MEMORY_CATALOG_REFRESH_SECS`, default 300): inside SPCS its session
/// token rotates, and catalog and storage tokens expire after about an hour.
fn catalog_refresh() -> Duration {
    std::env::var("AMPUP_MEMORY_CATALOG_REFRESH_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(300), Duration::from_secs)
}
const SNIPPET_EPISODES: usize = 8;
const MAX_BODY: usize = 1 << 20;
/// `/ingest` carries record bodies, so it takes more per request than the query routes.
const MAX_INGEST_BODY: usize = 8 << 20;
/// `/runs` carries a batch of runs' traces (up to [`crate::runs::MAX_BATCH`]), so it takes more still.
const MAX_RUNS_BODY: usize = 16 << 20;
/// Most episodes one `/ingest` request commits; a connector splits larger batches.
const MAX_INGEST_EPISODES: usize = 500;
const MAX_ROWS: usize = 100;
/// Most facts one search answers (`/search`'s `k`, `search_memory`'s), and how deep its pages reach.
const MAX_K: usize = 500;
const MAX_DEPTH: usize = 2000;
/// Not a valid ACL user id (has a space), so no `user:` entry can ever match it. A local server writes every note
/// as it, so the built-in `personal` schema names approved apps' notes by it (`mcp:remember_memory:service caller:app:`):
/// renamed, change that schema too.
pub(crate) const SERVICE_PRINCIPAL: &str = "service caller";

struct State {
    /// The URL callers reach this server at, as sign-in discovery names it (`resource`, `WWW-Authenticate`):
    /// `AMPUP_MEMORY_PUBLIC_URL`, never a request's own `Host` ([`public_url`]).
    public_url: String,
    /// See [`Options::loopback_only`].
    loopback_only: bool,
    /// See [`Options::writes_here`].
    writes_here: bool,
    /// Where a held key's writes wait for the local caller's approval (`held`): `serve --local`'s alone.
    held: Option<held::Queue>,
    /// See [`Options::any_scope`].
    any_scope: bool,
    /// See [`Options::workspaces`].
    workspaces: bool,
    store: RwLock<Arc<Store>>,
    scope: Scope,
    /// Every caller gets these groups (e.g. the app's audience); with Snowflake caller identity, also the
    /// `role:<NAME>` entries of the ACL roles they hold.
    groups: Vec<String>,
    /// `AMPUP_MEMORY_CALLER_IDENTITY=snowflake`: each request runs as the Snowflake user who made it. On the
    /// public port that's whoever Snowflake's caller token proves (executeAsCaller); requests without one
    /// are refused. On the internal port (`AMPUP_MEMORY_FN_PORT`, reached only by the app's own service
    /// functions) the app's wrappers pass the identity, with `fn_secret` to prove the call is theirs.
    /// `AMPUP_MEMORY_CALLER_IDENTITY=google` (Cloud Run): each request runs as the Google identity in its ID token,
    /// which Cloud Run IAM has already checked and Google's tokeninfo confirms. A token of the BigQuery
    /// connection's service account (`AMPUP_MEMORY_BIGQUERY_CALLER`) instead runs as the request's `sessionUser`, the
    /// user whose query called the remote function.
    /// Unset: one fixed principal with `groups`, as before.
    /// Several, comma-separated (`snowflake,token`): the first whose credential a request carries decides,
    /// and a credential that source refuses is refused, never tried on the next.
    sources: Vec<Identity>,
    fn_secret: Option<String>,
    /// Google identity: whether Cloud Run IAM was last confirmed to verify callers (checked at start and on each
    /// refresh); until it is, signature-stripped tokens are refused.
    cloud_run_verifies: std::sync::atomic::AtomicBool,
    /// Google identity: this service's own URLs, read with that check; tokens minted for them are ours.
    service_urls: RwLock<Vec<String>>,
    /// Google identity without `AMPUP_MEMORY_BIGQUERY_CALLER`: BigQuery's service agent's subject id, learned once by
    /// calling `AMPUP_MEMORY_WHOAMI_FUNCTION` (a remote function on `/whoami`) with a fresh nonce. The nonce shows in
    /// BigQuery's job history, so it only counts while that one query runs (`learning`), only from a token without
    /// an email (as BigQuery's are), and only if exactly one subject presented it; otherwise nothing is learned.
    learned_bigquery: RwLock<Option<String>>,
    learning: std::sync::Mutex<Option<(String, Vec<String>)>>,
    /// Set once `/ingest` has made sure the served scope's tables exist (a fresh deployment has none).
    scope_ready: tokio::sync::OnceCell<()>,
    /// Verified callers by token hash, for the token's life.
    callers: std::sync::Mutex<HashMap<String, (std::time::Instant, Principal)>>,
    /// Membership changes pushed to `/closure`, applied on top of each caller's token.
    closures: auth::ClosureStore,
    /// A catalog handed in by the embedder; otherwise each refresh builds one from the environment.
    catalog: Option<Arc<dyn iceberg::Catalog>>,
    /// Every caller must select an org or team they belong to (`AMPUP_MEMORY_DIRECTORY=required`, or
    /// `memstore serve directory`); otherwise a caller who selects none reads `scope`, as before.
    directory_only: bool,
    /// Scopes callers have selected, kept indexed alongside `scope`.
    served: std::sync::Mutex<std::collections::BTreeSet<Scope>>,
    /// One check of a scope's tables at a time ([`State::serve`]): the requests that select a scope this server
    /// doesn't serve yet wait for the one check, not a dozen catalog loads each.
    serving: std::sync::Mutex<HashMap<Scope, Arc<tokio::sync::Mutex<()>>>>,
    /// When each scope was last selected by a request (or loaded by the start's warm-up), so [`keep_warm`] keeps
    /// loaded only the scopes someone reads: a new server's first caller finds them as warm as the last one found
    /// the old server's, and a scope nobody has read for [`keep_warm_idle`] is left to its next reader.
    read_at: std::sync::Mutex<HashMap<Scope, Instant>>,
    /// When `/installations` last gave a held list, so [`keep_warm`] keeps the cached installations from passing the
    /// hard staleness limit while such lists come now and then (a plan page opened every few minutes), and stops when
    /// they don't.
    installations_listed_at: std::sync::Mutex<Option<Instant>>,
    /// When `/admin` `show` was last asked: what it reads is kept warm for a while after ([`keep_warm`]).
    shown_at: std::sync::Mutex<Option<Instant>>,
    /// Orgs' identity providers and service keys as last read from the directory: when, and the fold they were
    /// read from.
    providers: std::sync::Mutex<
        Option<(
            std::time::Instant,
            Arc<crate::people::directory::Folded>,
            DirectoryAuth,
        )>,
    >,
    /// Seals orgs' provider client secrets for the directory, and opens them (`AMPUP_MEMORY_SECRET_KEY`).
    secret_key: Option<auth::secret::SecretKey>,
    /// Where `env:` client secrets are looked up: the process environment unless the embedder gave one.
    secret_env: Option<HashMap<String, String>>,
    /// Sign-ins, refusals and key use, buffered until they are written (`crate::audit`).
    audit: Arc<audit::Recorder>,
    /// Service keys' last use as this server saw it, by sha256. Written to the catalog's usage table by
    /// [`flush_key_uses`], at most once per key per [`KEY_USE_FLUSH`]: never one write per request.
    key_uses: std::sync::Mutex<HashMap<String, KeyUse>>,
    /// Wakes [`flush_key_uses`]: a key has a use that is due to be written.
    key_use_due: tokio::sync::Notify,
    /// `/metrics` (`crate::metrics`).
    metrics: Arc<metrics::Metrics>,
    /// Per-key and per-person token buckets (`AMPUP_MEMORY_RATE_LIMIT`), this replica's own.
    limiter: ratelimit::Limiter,
    /// When the last index update that brought every served scope up to date started.
    index_ok: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    started: std::time::Instant,
    /// The last inventory payload made (`crate::telemetry::Inventory`), which `GET /telemetry` shows.
    inventory: std::sync::Mutex<Option<crate::telemetry::Envelope>>,
    /// The control plane last answered `per_org` (a hosted deployment): the advice payload carries each org's
    /// totals (`crate::telemetry::Advice::orgs`). False before it answers this process.
    per_org: std::sync::atomic::AtomicBool,
    /// What the control plane last said this deployment may do (`crate::telemetry::Limits`): ingestion
    /// and asks stop while it says so. Kept until its next answer that says otherwise.
    limits: RwLock<crate::telemetry::Limits>,
    /// `AMPUP_MEMORY_BYOK=on`: `ask_memory` answers on the customer's own model key, counted as `asks_byok`.
    byok: bool,
    /// Whether the start's warm-up is done (or gave up at its bound): `/ready` says 200 from then on.
    ready: std::sync::atomic::AtomicBool,
    /// Whether this server does the background writing (`writer`): one server per catalog at a time.
    writer: Arc<writer::Lease>,
    /// What this server says of its non-admin file keys (`file_keys`).
    file_keys: file_keys::Report,
    /// What this server does (`AMPUP_MEMORY_ROLE`), read once as it starts.
    role: Role,
    /// Scopes from the directory whose tables the background loops' walks ([`ScopeWalk`]) have completed
    /// (`ensure_scope`: a scope written by an older engine may lack a table added since), shared by them.
    walked: tokio::sync::Mutex<std::collections::BTreeSet<Scope>>,
    /// The background work's tasks (extraction, summarising, compiling, advice, sessions, index updates):
    /// stopped before the writer lease is released at shutdown.
    background: std::sync::Mutex<Vec<tokio::task::AbortHandle>>,
    /// The stores background work writes through ([`State::writing_store`]) still in use: at shutdown, what
    /// they are committing lands before the lease goes.
    writing: std::sync::Mutex<Vec<std::sync::Weak<Store>>>,
    /// Stopping (SIGTERM): `/ready` answers 503 so the server is taken out of rotation, while it goes on
    /// answering for a few seconds (`AMPUP_MEMORY_SHUTDOWN_DRAIN_SECS`).
    stopping: std::sync::atomic::AtomicBool,
    /// Past the drain (true): each open connection answers the request it is on and closes, an idle one at
    /// once. Every open connection holds a receiver, so the last one closing is seen here.
    closing: tokio::sync::watch::Sender<bool>,
    /// Why the start's warm-up hasn't succeeded yet (the directory or the served scope failed to load), if
    /// it failed: `/ready` says so.
    warm_error: std::sync::Mutex<Option<String>>,
    /// This server has its own team csv (`AMPUP_MEMORY_TEAM_CSV`).
    team_file: bool,
}

impl State {
    /// Note that a request read `scope` just now, which keeps it warm for a while ([`keep_warm`]).
    fn read(&self, scope: &Scope) {
        self.read_at
            .lock()
            .unwrap()
            .insert(scope.clone(), Instant::now());
    }

    /// Serve `scope` from now on: its tables checked (made where missing, [`Store::ensure_scope`]) once, by the
    /// first request that selects it or by the start's warm-up. The requests arriving meanwhile (Studio's Home asks
    /// for its parts all at once) wait for that one check rather than each making its own, and a check that fails
    /// is made again by the next.
    async fn serve(&self, store: &Store, scope: &Scope) -> Result<()> {
        if self.served.lock().unwrap().contains(scope) {
            return Ok(());
        }
        let gate = self
            .serving
            .lock()
            .unwrap()
            .entry(scope.clone())
            .or_default()
            .clone();
        let _one = gate.lock().await;
        if self.served.lock().unwrap().contains(scope) {
            return Ok(());
        }
        store.ensure_scope(scope).await?;
        self.served.lock().unwrap().insert(scope.clone());
        self.serving.lock().unwrap().remove(scope);
        Ok(())
    }

    /// The store background work writes through: fenced by the writer lease, so a commit is refused once
    /// this server no longer holds it, however far into a round it is.
    fn writing_store(&self) -> Arc<Store> {
        let store = self.store.read().unwrap().clone();
        let store = Arc::new((*store).clone().fenced(self.writer.fence()));
        let mut writing = self.writing.lock().unwrap();
        writing.retain(|w| w.strong_count() > 0);
        writing.push(Arc::downgrade(&store));
        store
    }

    /// Run `work` as background writing: stopped at shutdown before the writer lease is released. Its catalog
    /// loads count as `name`'s ([`crate::loads`]).
    fn background(
        &self,
        name: &'static str,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        // In an org scope of its own, so a round can say which org it works for ([`LogOrg`]): to start with, the org
        // the task starting it works for (a request's, whose model work it goes on with), none for a server's loop.
        let task = crate::log_org::spawn(crate::loads::by(name, work));
        let mut tasks = self.background.lock().unwrap();
        tasks.retain(|t| !t.is_finished());
        tasks.push(task.abort_handle());
    }
}

/// While held, the org this task works for is `scope`'s ([`crate::log_org`]): its log lines name it and its model
/// calls count against it ([`crate::limits`]). The org before comes back when it drops. Only in a task that runs one
/// scope at a time ([`State::background`]'s); work run side by side in one task takes [`crate::log_org::with`] each.
struct LogOrg(Option<String>);

impl LogOrg {
    fn of(scope: &Scope) -> LogOrg {
        let was = crate::log_org::current();
        crate::log_org::set(scope.org_name());
        LogOrg(was)
    }
}

impl Drop for LogOrg {
    fn drop(&mut self) {
        crate::log_org::set(self.0.as_deref());
    }
}

/// The status an org's limit answers with ([`crate::limits::LimitReached::status`]).
fn limit_status(l: &crate::limits::LimitReached) -> StatusCode {
    StatusCode::from_u16(l.status()).unwrap_or(StatusCode::PAYMENT_REQUIRED)
}

/// A service key's last use, as one server saw it.
struct KeyUse {
    org: String,
    name: String,
    /// µs since the epoch.
    seen: i64,
    /// The last `seen` written to the usage table, and when.
    flushed: Option<(i64, std::time::Instant)>,
}

/// A key's use is written at most this often: `apikey list` says when a key was last used to within
/// this (exactly, when it asks the server that saw it).
const KEY_USE_FLUSH: Duration = Duration::from_secs(3600);

/// How long a server start waits out a throttled or failing catalog before it gives up.
const STARTUP_CATALOG_WAIT: Duration = Duration::from_secs(300);

impl KeyUse {
    fn due(&self) -> bool {
        match self.flushed {
            None => true,
            Some((at, when)) => self.seen > at && when.elapsed() >= KEY_USE_FLUSH,
        }
    }
}

impl State {
    /// A service key authenticated: note it, and wake the flusher if its use is due to be written.
    fn key_used(&self, k: &auth::OrgKey) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as i64);
        let mut uses = self.key_uses.lock().unwrap();
        let u = uses.entry(k.sha256.clone()).or_insert_with(|| KeyUse {
            org: k.org.clone(),
            name: k.name.clone(),
            seen: 0,
            flushed: None,
        });
        u.seen = u.seen.max(now);
        if u.due() {
            self.key_use_due.notify_one();
        }
    }

    /// When each key was last used: the usage table, overlaid with what this server saw since.
    async fn key_usage(&self, store: &Store) -> HashMap<String, i64> {
        let mut usage = store.key_usage().await.unwrap_or_else(|e| {
            eprintln!("key usage unavailable: {e:#}");
            HashMap::new()
        });
        for (sha, u) in self.key_uses.lock().unwrap().iter() {
            let e = usage.entry(sha.clone()).or_default();
            *e = (*e).max(u.seen);
        }
        usage
    }
}

/// Write keys' due uses to the usage table, all of them in one append, whenever [`State::key_used`] says
/// one is due. A failed write is retried a minute later.
async fn flush_key_uses(state: Arc<State>) {
    loop {
        state.key_use_due.notified().await;
        let due: Vec<(String, String, String, i64)> = {
            let mut uses = state.key_uses.lock().unwrap();
            uses.iter_mut()
                .filter(|(_, u)| u.due())
                .map(|(sha, u)| {
                    u.flushed = Some((u.seen, std::time::Instant::now()));
                    (sha.clone(), u.org.clone(), u.name.clone(), u.seen)
                })
                .collect()
        };
        let store = state.store.read().unwrap().clone();
        if let Err(e) = store.append_key_usage(&due).await {
            eprintln!("key usage not recorded (retrying in a minute): {e:#}");
            {
                let mut uses = state.key_uses.lock().unwrap();
                for (sha, ..) in &due {
                    if let Some(u) = uses.get_mut(sha) {
                        u.flushed = None;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
            state.key_use_due.notify_one();
        }
    }
}

impl State {
    /// An `env:` client secret's variable, as this server sees it: by its new name, where a reference written
    /// before the rename names the old one (`MEMSTORE_IDP_SECRET_…`).
    fn secret_var(&self, name: &str) -> Option<String> {
        let name = crate::naming::env_name(name);
        match &self.secret_env {
            Some(m) => m.get(name.as_ref()).cloned(),
            None => auth::secret::process_env(&name),
        }
    }
}

/// What the directory says about signing in: orgs' identity providers and their service keys.
#[derive(Clone, Default)]
struct DirectoryAuth {
    providers: Vec<auth::OrgProvider>,
    keys: Vec<auth::OrgKey>,
    /// Orgs bound to an Auth0 Organization, each with its id.
    auth0_orgs: Vec<(String, String)>,
}

impl State {
    /// Audiences a signature-intact Google token may be minted for: `AMPUP_MEMORY_ID_AUDIENCE` plus this service's URLs.
    fn audiences(&self) -> Vec<String> {
        let mut a = match self.google() {
            Some(Identity::Google { audiences, .. }) => audiences.clone(),
            _ => vec![],
        };
        a.extend(self.service_urls.read().unwrap().iter().cloned());
        a
    }
}

// A handful per server, built once at start: the size gap between variants costs nothing.
#[allow(clippy::large_enum_variant)]
enum Identity {
    Fixed,
    Snowflake,
    /// `AMPUP_MEMORY_CALLER_IDENTITY=token`: a per-org API key (`msk_...`, service callers) or a signed JWT
    /// (a user's identity and groups, passed on by the app). Keys come from `AMPUP_MEMORY_API_KEYS` (JSON
    /// rows of `{id, sha256, user, groups, admin}`); JWTs are checked with `AMPUP_MEMORY_JWT_SECRET` (HS256)
    /// or `AMPUP_MEMORY_JWT_PUBLIC_KEY` (RS256) against `AMPUP_MEMORY_JWT_ISSUER`, `AMPUP_MEMORY_JWT_AUDIENCE` and
    /// the deployment's `AMPUP_MEMORY_ORG`.
    Token(auth::TokenAuth),
    Google {
        bigquery: Option<String>,
        audiences: Vec<String>,
        /// IAP in front of the service (`AMPUP_MEMORY_IAP_AUDIENCE`): people arrive with its assertion header.
        iap: Option<auth::Iap>,
    },
}

/// Caller tokens are valid for about two minutes; a cached identity never outlives that.
const CALLER_TTL: Duration = Duration::from_secs(110);

/// What a caller can hand `serve_with` instead of the environment: a catalog to serve (so an embedding
/// process, or a test, shares its catalog with the server) and token auth.
#[derive(Default)]
pub struct Options {
    /// The public port already bound (a test binds port 0 and reads the port back): no other process can take
    /// the port between choosing and binding it. `port` is then only its number, for the logs.
    pub listener: Option<std::net::TcpListener>,
    pub catalog: Option<Arc<dyn iceberg::Catalog>>,
    pub token_auth: Option<auth::TokenAuth>,
    /// Where disabled users are kept across restarts (`AMPUP_MEMORY_DISABLED_FILE` otherwise).
    pub disabled_file: Option<std::path::PathBuf>,
    /// Every caller must select an org or team they belong to (`AMPUP_MEMORY_DIRECTORY=required` otherwise).
    pub directory_only: bool,
    /// A pilot team's csv (`AMPUP_MEMORY_TEAM_CSV` otherwise): each person's closure comes from it.
    pub team_csv: Option<std::path::PathBuf>,
    /// The caller-identity sources, as `AMPUP_MEMORY_CALLER_IDENTITY` names them (that variable otherwise).
    pub identity: Option<String>,
    /// The key orgs' provider client secrets are sealed with (`AMPUP_MEMORY_SECRET_KEY` otherwise).
    pub secret_key: Option<auth::secret::SecretKey>,
    /// The environment `env:AMPUP_MEMORY_IDP_SECRET_…` client secrets are read from (the process's otherwise).
    pub secret_env: Option<HashMap<String, String>>,
    /// How often buffered audit events are written (`AMPUP_MEMORY_AUDIT_FLUSH_SECS` otherwise).
    pub audit_flush: Option<Duration>,
    /// Stop serving when notified (as on SIGTERM or Ctrl-C otherwise), writing buffered audit events first.
    pub shutdown: Option<Arc<tokio::sync::Notify>>,
    /// The port `/metrics` is served on to anyone who reaches it (`AMPUP_MEMORY_METRICS_PORT` otherwise;
    /// neither: `/metrics` is on the public port, to the operator's admin key only).
    pub metrics_port: Option<u16>,
    /// The per-key and per-person rate limit (`AMPUP_MEMORY_RATE_LIMIT` otherwise), e.g. `60/min:120`.
    pub rate_limit: Option<String>,
    /// Ingest keys' rate limit (`AMPUP_MEMORY_INGEST_RATE_LIMIT` otherwise).
    pub ingest_rate_limit: Option<String>,
    /// Where the search index lives (`AMPUP_MEMORY_INDEX_URI` otherwise).
    pub index_base: Option<String>,
    /// The address to listen on (`AMPUP_MEMORY_SERVE_BIND` otherwise, else 127.0.0.1).
    pub bind: Option<String>,
    /// Answer only requests addressed to this machine by name (`Host` and any `Origin` are 127.0.0.1,
    /// localhost or [::1]), so a web page that rebinds its own domain to 127.0.0.1 can't reach a server
    /// that has no sign-in. Such a server (`serve --local`, the only one that sets it) also serves the Studio, the
    /// web page for looking at your memory, at `/studio/` (`studio`).
    pub loopback_only: bool,
    /// Read the sources named in this directory's `sources.json` (`crate::sources`) and write what they hold as
    /// the server's groups: `serve --local`, the only one that sets it.
    pub sources_dir: Option<std::path::PathBuf>,
    /// `remember_memory` and `/remember` commit straight into the served scope, whatever it is (a single
    /// person's own store: `serve --local`). Otherwise only an org's or team's memory the directory gave the
    /// caller is written this way.
    pub writes_here: bool,
    /// The dev loop's server, which identifies no one and listens on 127.0.0.1 only, reads any scope in its
    /// catalog that a request names with `?scope=` (`AMPUP_MEMORY_SERVE_ANY_SCOPE=1` otherwise), so one memory
    /// browser sees everything a developer loaded. Refused at start with caller identity or another bind.
    pub any_scope: bool,
    /// A server that identifies no one also serves workspaces ([`crate::workspace`]) side by side
    /// (`AMPUP_MEMORY_SERVE_WORKSPACES=1` otherwise): a request selects one as it would an org (`x-memstore-org`,
    /// `?org=`), and gets that workspace's memory read as the server's groups. Orgs that aren't workspaces
    /// stay out of reach. With caller identity, workspaces are selected through the directory like any org.
    pub workspaces: bool,
    /// A second port, on 127.0.0.1, that answers only callers with one of the served org's keys (`--keyed-port`,
    /// `serve --local` only): what a front proxy on this machine forwards to, so the callers it lets in are never
    /// the local caller. Every request there carries a reader or writer key of the served org (made by the local
    /// caller with `/admin` `create_key`) and is refused without one; it reads (and a writer key writes) as the
    /// local caller, never as its admin, and only the memory routes ([`KEYED_ROUTES`]) are answered there.
    pub keyed_port: Option<u16>,
}

pub async fn serve(port: u16, scope: Scope, groups: Vec<String>) -> Result<()> {
    serve_with(port, scope, groups, Options::default()).await
}

pub async fn serve_with(
    port: u16,
    scope: Scope,
    groups: Vec<String>,
    options: Options,
) -> Result<()> {
    cell::check();
    crate::absence::register();
    let role = role().map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        !(role == Role::Serve
            && std::env::var("AMPUP_MEMORY_WRITER_LEASE").is_ok_and(|v| v == "off")),
        "AMPUP_MEMORY_ROLE=serve with AMPUP_MEMORY_WRITER_LEASE=off: a server that never writes in the background can't \
         be its catalog's only writer"
    );
    let catalog = options.catalog;
    let public = options.listener;
    let secret_key = match options.secret_key {
        Some(k) => Some(k),
        None => auth::secret::SecretKey::from_env()?,
    };
    // Directory snapshots are sealed with the same key, and only one it sealed loads without the log.
    let mut store = Store::new(match &catalog {
        Some(c) => c.clone(),
        None => platform::catalog_from_env().await?,
    })
    .with_directory_key(secret_key.clone());
    if let Some(base) = &options.index_base {
        store = store.with_index_base(base.clone());
    }
    // A fresh install has no tables yet. A cell other than the served scope's (`serve org` on an org's own cell)
    // never opens it: that memory is the default cell's.
    // A throttled or failing catalog waits here rather than exits: BigLake's read quota is per minute, and a
    // rollout's pods crash-looping on it each spend more of it on every restart. This loop is the one layer
    // that retries (the calls inside try once), with the same jittered backoff as every other retry.
    let started = Instant::now();
    for retry in 0u32.. {
        let opened = crate::retry::without_retries(async {
            match memstore_core::cell::holds(&scope) {
                true => store.ensure_scope(&scope).await,
                false => store.ensure_system().await,
            }
        })
        .await;
        match opened {
            Err(e) if crate::is_transient(&e) && started.elapsed() < STARTUP_CATALOG_WAIT => {
                let wait = crate::retry::backoff(&e, retry);
                eprintln!("memstore: catalog unavailable at start, retrying in {wait:?}: {e:#}");
                tokio::time::sleep(wait).await;
            }
            r => {
                r?;
                break;
            }
        }
    }
    let spec = options
        .identity
        .or_else(|| std::env::var("AMPUP_MEMORY_CALLER_IDENTITY").ok());
    let sources = sources_from(spec.as_deref(), options.token_auth).await?;
    // Loopback unless told otherwise: the caller identity header is only trustworthy behind
    // Snowflake's service-function ingress (a non-public SPCS endpoint sets AMPUP_MEMORY_SERVE_BIND).
    let bind = match options.bind {
        Some(b) => b,
        None => std::env::var("AMPUP_MEMORY_SERVE_BIND").unwrap_or_else(|_| "127.0.0.1".into()),
    };
    let shown_port = public
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map_or(port, |a| a.port());
    let token_on = sources.iter().any(|i| matches!(i, Identity::Token(_)));
    let public_url = public_url(&bind, shown_port, token_on)?;
    let disabled_file = options.disabled_file.or_else(|| {
        std::env::var("AMPUP_MEMORY_DISABLED_FILE")
            .ok()
            .map(Into::into)
    });
    let closures = match disabled_file {
        Some(path) => auth::ClosureStore::with_disabled_file(path)?,
        None => {
            if sources.iter().any(|i| matches!(i, Identity::Token(_))) {
                eprintln!(
                    "AMPUP_MEMORY_DISABLED_FILE is not set: disabled users are forgotten on restart"
                );
            }
            Default::default()
        }
    };
    let team_path = options
        .team_csv
        .or_else(|| std::env::var("AMPUP_MEMORY_TEAM_CSV").ok().map(Into::into));
    let team_file = team_path.is_some();
    if let Some(path) = team_path {
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("AMPUP_MEMORY_TEAM_CSV {}", path.display()))?;
        let team =
            team::Team::parse(&text).with_context(|| format!("team csv {}", path.display()))?;
        eprintln!(
            "team csv: {} people from {}",
            team.people().len(),
            path.display()
        );
        closures.set_team(team.closures().into_iter().collect());
    }
    let snowflake_callers = sources.iter().any(|i| matches!(i, Identity::Snowflake));
    let fn_secret = std::env::var("AMPUP_MEMORY_FN_SECRET")
        .ok()
        .filter(|s| s.len() >= 16);
    anyhow::ensure!(
        !snowflake_callers || std::env::var("AMPUP_MEMORY_FN_PORT").is_err() || fn_secret.is_some(),
        "AMPUP_MEMORY_FN_PORT needs AMPUP_MEMORY_FN_SECRET (16+ chars)"
    );
    let limiter = ratelimit::Limiter::configured(options.rate_limit, options.ingest_rate_limit)?;
    crate::telemetry::DeploymentId::from_env().context("AMPUP_MEMORY_DEPLOYMENT_ID")?;
    if let Some(cap) = crate::workspace::deployment_cap()? {
        eprintln!("memstore: capped at {cap} episodes (AMPUP_MEMORY_MAX_EPISODES)");
    }
    let metrics = Arc::new(metrics::Metrics::new());
    metrics.register_dir(store.directory_metrics());
    metrics.register(Box::new(crate::extract::MODEL_TOKENS.clone()));
    metrics.register(Box::new(crate::limits::UNATTRIBUTED.clone()));
    metrics.register(Box::new(crate::extract::REFUSED_FACTS.clone()));
    metrics.register(Box::new(crate::extract::EXTRACTED_FACTS.clone()));
    metrics.register(Box::new(crate::search::embed_cache::LOOKUPS.clone()));
    metrics.register(Box::new(crate::extract::cache::CALLS.clone()));
    metrics.register(Box::new(crate::metrics::STORE_COMMIT_FAILURES.clone()));
    metrics.register(Box::new(crate::metrics::EXPIRED_KEY_REFUSALS.clone()));
    // This server's own keys file, whichever other servers share the process (tests run many in one).
    metrics.register_keys_file(
        &sources
            .iter()
            .find_map(|i| match i {
                Identity::Token(a) => Some(a.keys_file_metrics().clone()),
                _ => None,
            })
            .unwrap_or_default(),
    );
    metrics.register(Box::new(routing::SLOW_ROUTES.clone()));
    metrics.register(Box::new(crate::metrics::EXTRACTION_BACKLOG.clone()));
    metrics.register(Box::new(crate::metrics::CACHE_BYTES.clone()));
    metrics.register_memory();
    metrics.register(Box::new(crate::metrics::WRITER_LEASE_HELD.clone()));
    metrics.register(Box::new(crate::metrics::WRITER_LEASE_FAILING.clone()));
    metrics.register(Box::new(crate::metrics::LEDGER_DATA_FILES.clone()));
    metrics.register(Box::new(crate::metrics::LEDGER_COMPACTED_AT.clone()));
    metrics.register(Box::new(crate::metrics::LEDGER_COMPACTION_SECONDS.clone()));
    metrics.register(Box::new(crate::metrics::VIS_READS.clone()));
    metrics.register(Box::new(crate::metrics::VIS_LAG_REFUSED.clone()));
    metrics.register(Box::new(crate::metrics::VIS_BUILD_SECONDS.clone()));
    metrics.register(Box::new(crate::metrics::VIS_ORACLE_DIVERGENCE.clone()));
    metrics.register(Box::new(crate::metrics::VIS_BUILDS.clone()));
    metrics.register(Box::new(crate::metrics::PROPOSAL_READS.clone()));
    metrics.register(Box::new(crate::metrics::KEPT_ANSWERS_SERVED.clone()));
    metrics.register(Box::new(crate::metrics::PROPOSAL_READ_DIVERGENCE.clone()));
    metrics.register(Box::new(crate::metrics::MAIN_VISIBLE_SECONDS.clone()));
    metrics.register(Box::new(
        crate::metrics::MAIN_VISIBLE_ORACLE_DIVERGENCE.clone(),
    ));
    metrics.register(Box::new(crate::metrics::FACTS_PLANS.clone()));
    metrics.register(Box::new(crate::metrics::LEDGER_COMPACTION_FAILURES.clone()));
    metrics.register(Box::new(
        crate::metrics::LEDGER_COMPACTION_CLI_NEEDED.clone(),
    ));
    let recorder = audit::Recorder::new();
    metrics.register_audit(recorder.metrics());
    metrics.register(Box::new(crate::audit_sink::SINK_FAILURES.clone()));
    metrics.register(Box::new(crate::pii::REDACTIONS.clone()));
    if let Some(sink) = crate::audit_sink::from_env()? {
        recorder.set_sink(sink);
    }
    let metrics_port = match options.metrics_port {
        Some(p) => Some(p),
        None => match std::env::var("AMPUP_MEMORY_METRICS_PORT") {
            Ok(p) => Some(
                p.parse()
                    .context("AMPUP_MEMORY_METRICS_PORT is a port number")?,
            ),
            Err(_) => None,
        },
    };
    let store = Arc::new(store);
    let state = Arc::new(State {
        public_url,
        loopback_only: options.loopback_only,
        writes_here: options.writes_here,
        held: options
            .sources_dir
            .as_ref()
            .map(|d| held::Queue::new(d.join("held"))),
        any_scope: options.any_scope
            || std::env::var("AMPUP_MEMORY_SERVE_ANY_SCOPE").is_ok_and(|v| v == "1"),
        workspaces: options.workspaces
            || std::env::var("AMPUP_MEMORY_SERVE_WORKSPACES").is_ok_and(|v| v == "1"),
        store: RwLock::new(store),
        scope,
        groups,
        sources,
        fn_secret,
        cloud_run_verifies: Default::default(),
        service_urls: Default::default(),
        learned_bigquery: Default::default(),
        learning: Default::default(),
        scope_ready: Default::default(),
        callers: Default::default(),
        closures,
        catalog,
        directory_only: options.directory_only
            || std::env::var("AMPUP_MEMORY_DIRECTORY").is_ok_and(|v| v == "required"),
        served: Default::default(),
        serving: Default::default(),
        read_at: Default::default(),
        installations_listed_at: Default::default(),
        shown_at: Default::default(),
        providers: Default::default(),
        secret_key,
        secret_env: options.secret_env,
        audit: recorder,
        key_uses: Default::default(),
        key_use_due: Default::default(),
        metrics,
        limiter,
        index_ok: Default::default(),
        started: std::time::Instant::now(),
        inventory: Default::default(),
        per_org: Default::default(),
        limits: Default::default(),
        byok: byok_from_env()?,
        ready: Default::default(),
        writer: writer_lease(role),
        file_keys: Default::default(),
        role,
        walked: Default::default(),
        background: Default::default(),
        writing: Default::default(),
        stopping: Default::default(),
        closing: Default::default(),
        warm_error: Default::default(),
        team_file,
    });
    if state.directory_only {
        crate::extract::readers_through_directory();
    }
    // Answers shared between servers (`AMPUP_MEMORY_SHARED_ANSWERS=object`): kept beside this catalog's tables,
    // purged on every loss from here on, and swept of those past their time to live.
    if crate::shared_answers::mode() == crate::shared_answers::Mode::Object {
        let st = state.clone();
        let object = Arc::new(crate::shared_answers::ObjectAnswers::new(move || {
            st.store.read().unwrap().clone()
        }));
        match crate::shared_answers::install(object.clone()) {
            Ok(()) => {
                eprintln!("shared answers: kept in the object store, beside the catalog's tables");
                tokio::spawn(object.sweep_every(crate::shared_answers::SWEEP_EVERY));
            }
            Err(e) => eprintln!("shared answers: {e:#}"),
        }
    }
    let st = state.clone();
    tokio::spawn(
        state
            .writer
            .clone()
            .run(move || (**st.store.read().unwrap()).clone()),
    );
    // Audit events are written in batches, never per request.
    let writer = state.clone();
    tokio::spawn(state.audit.clone().flush_every(
        options.audit_flush.unwrap_or_else(audit::flush_interval),
        move || writer.store.read().unwrap().clone(),
    ));
    // Non-admin file keys: each is named in the log (`ALERT` where this server ignores it) and in
    // `memstore_file_keys` once the directory is read, and the writer imports those it can (`file_keys`).
    state
        .metrics
        .register(Box::new(state.file_keys.gauge.clone()));
    tokio::spawn(flush_key_uses(state.clone()));
    if state.token_auth().is_some_and(|a| a.keys_file().is_some()) {
        tokio::spawn(keys_file_watch(state.clone()));
    }
    // Session rows are committed in batches, never per step (`crate::sessions::flush`).
    tokio::spawn(crate::sessions::flush_every());
    // How many sessions' ends were under way, and refused for now, each minute.
    tokio::spawn(crate::sessions::log_ends());
    // What this process counts (usage, alert readings), written for whichever process sends telemetry.
    let usage_persist = match std::env::var("AMPUP_MEMORY_USAGE_PERSIST_SECS") {
        Ok(v) => Duration::from_secs(
            v.parse::<u64>()
                .context("AMPUP_MEMORY_USAGE_PERSIST_SECS")?
                .max(5),
        ),
        Err(_) => Duration::from_secs(60),
    };
    tokio::spawn(reports::run(state.clone(), usage_persist));
    // Another cell's orgs can't be opened by the sender: such a cell measures what they hold itself, for its reports.
    if !cell::is_default() {
        tokio::spawn(reports::measure_cell(state.clone(), inventory_every()?));
    }
    // Sources this machine reads by itself (`serve --local`): GitHub repositories with the token it already holds,
    // Linear teams with the key in its environment, Sentry projects with a token it finds.
    if let Some(dir) = options.sources_dir.clone() {
        let st = state.clone();
        let acl: Vec<String> = st.groups.iter().map(|g| format!("group:{g}")).collect();
        let write = move |body: Value| -> futures::future::BoxFuture<'static, Result<usize>> {
            let st = st.clone();
            Box::pin(async move {
                let bytes = serde_json::to_vec(&body)?;
                let out =
                    ingest_episodes(&st, &st.scope, "sources", &bytes, None, false, false).await?;
                Ok(out["committed"].as_u64().unwrap_or(0) as usize)
            })
        };
        state.background("sources", crate::sources::run(dir, acl, write));
    }
    // What held keys wrote and is due (a session of an auto-approved app open 6 hours) is approved on a timer too, not
    // only when the next held write arrives (`held`).
    if state.held.is_some() && state.loopback_only {
        state.background("held", held::sweep_every(state.clone()));
    }
    if let Some(outbox) = crate::telemetry::Outbox::from_env()? {
        // The last limits answered hold until the control plane answers again.
        if let Some(l) = outbox.saved_limits() {
            if l != crate::telemetry::Limits::default() {
                eprintln!("telemetry: limits as last answered: {l:?}");
            }
            *state.limits.write().unwrap() = l;
        }
        let every = match std::env::var("AMPUP_MEMORY_TELEMETRY_INTERVAL_SECS") {
            Ok(v) => Duration::from_secs(
                v.parse::<u64>()
                    .context("AMPUP_MEMORY_TELEMETRY_INTERVAL_SECS")?
                    .max(5),
            ),
            Err(_) => Duration::from_secs(60),
        };
        let inventory_every = inventory_every()?;
        let alerts_every = match std::env::var("AMPUP_MEMORY_ALERTS_EVAL_SECS") {
            Ok(v) => Duration::from_secs(
                v.parse::<u64>()
                    .context("AMPUP_MEMORY_ALERTS_EVAL_SECS")?
                    .max(crate::alerts::MIN_EVAL_SECS),
            ),
            Err(_) => Duration::from_secs(crate::alerts::EVAL_SECS),
        };
        eprintln!(
            "telemetry: state every {}s, inventory every {}s and alerts evaluated every {}s, to the control plane; a copy of each payload in {}",
            every.as_secs(),
            inventory_every.as_secs(),
            alerts_every.as_secs(),
            outbox.mirror().display()
        );
        tokio::spawn(export_telemetry(
            state.clone(),
            outbox,
            every,
            inventory_every,
            alerts_every,
        ));
    }
    // The training log, if there is one, is swept of what the memory forgot by paths that don't know of it
    // (`crate::train_data`), every `AMPUP_MEMORY_TRAIN_LOG_SWEEP_SECS` (default 3600).
    if crate::extract::train_log::enabled() {
        // Only the orgs whose settings say `train_log` are logged: the directory is read before the first request
        // (an unreadable one logs nobody) and again every `AMPUP_MEMORY_TRAIN_LOG_FOLLOW_SECS` (default 30), so a
        // setting reaches every server soon.
        let store = state.store.read().unwrap().clone();
        follow_train_log(&store).await;
        let st = state.clone();
        let follow = std::env::var("AMPUP_MEMORY_TRAIN_LOG_FOLLOW_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map_or(Duration::from_secs(30), Duration::from_secs);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(follow).await;
                let store = st.store.read().unwrap().clone();
                follow_train_log(&store).await;
            }
        });
        let st = state.clone();
        let every = std::env::var("AMPUP_MEMORY_TRAIN_LOG_SWEEP_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map_or(Duration::from_secs(3600), Duration::from_secs);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                if !st.writer.holds() {
                    continue;
                }
                let store = st.store.read().unwrap().clone();
                sweep_train_log(&store, None).await;
            }
        });
    }
    // Each note is a fact too (`crate::note_facts`): the notes written before, or by a path that didn't write their
    // fact, get it here, each scope checked once every few hours.
    {
        let st = state.clone();
        let bg = st.clone();
        bg.background("note_facts", async move {
            let mut walk = ScopeWalk::default();
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                if !st.writer.holds() {
                    continue;
                }
                let store = st.writing_store();
                for scope in walk.next(&st, &store).await {
                    if !st.writer.holds() {
                        break;
                    }
                    if let Err(e) = crate::note_facts::backfill(&store, &scope).await {
                        eprintln!("notes: {scope}: their facts not written yet: {e:#}");
                    }
                }
            }
        });
    }
    // Sessions left open end once idle, and ended sessions that were routed advice are judged by the judge model
    // (`crate::sessions`; a small one, `AMPUP_MEMORY_JUDGE_MODEL`), every `AMPUP_MEMORY_SESSION_SWEEP_SECS` (default 60).
    {
        let st = state.clone();
        let every = std::env::var("AMPUP_MEMORY_SESSION_SWEEP_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map_or(Duration::from_secs(60), Duration::from_secs);
        let judge = crate::extract::Extractor::judge_from_env().unwrap_or_else(|e| {
            eprintln!("sessions aren't judged: {e:#}");
            None
        });
        // Where a scope asks for people's own advice sooner (`advice_personal_runs`), it is learned once their
        // sessions are rewarded or judged (`crate::advice_loop::personal_soon`), on the learning model.
        let learn = match crate::advice_loop::enabled() {
            true => crate::extract::Extractor::advice_from_env().unwrap_or_else(|e| {
                eprintln!("people's own advice isn't learned after their sessions: {e:#}");
                None
            }),
            false => None,
        };
        let bg = st.clone();
        bg.background("sessions", async move {
            // Its work waits on timers after a scope's last change: a session ends idle, so a changed scope is gone
            // over every five minutes for twice the idle time. A profile is folded a day after the last, a note it
            // cites gone (aged out of its retention, which no commit shows) is let go and notes are dreamed over
            // once a day: a settled scope is gone over hourly.
            let hour = Duration::from_secs(3600);
            let mut walk = ScopeWalk::waiting((crate::sessions::idle() * 2).max(hour))
                .every(Duration::from_secs(300))
                .rechecked(hour);
            loop {
                tokio::time::sleep(every).await;
                if !st.writer.holds() {
                    continue;
                }
                let store = st.writing_store();
                let dir = crate::people::directory::Directory::load(&store).await.ok();
                for scope in walk.next(&st, &store).await {
                    if !st.writer.holds() {
                        break;
                    }
                    // An org past its model allowance or its expiry: its sessions are judged, its profiles folded
                    // and its advice learned once it may ask a model again (`crate::limits`), not before.
                    if crate::limits::paused(scope.org_name()) {
                        continue;
                    }
                    let _org = LogOrg::of(&scope);
                    let learning = crate::advice_loop::judging()
                        && ((st.fixed() && scope == st.scope)
                            || dir.as_ref().is_some_and(|d| d.learns_advice(&scope)));
                    let signed = |asker: &str| format!("{REMEMBER_SOURCE}:{asker}:");
                    let mut settled = true;
                    match crate::sessions::sweep(
                        &store,
                        &scope,
                        judge.as_ref(),
                        learning,
                        crate::sessions::idle(),
                        signed,
                    )
                    .await
                    {
                        // Served facts waiting to be checked keep the scope gone over.
                        Ok(d) if d.facts_waiting + d.facts_checked > 0
                            && d.ended + d.judged + d.graded + d.unrewarded == 0 =>
                        {
                            settled = false
                        }
                        Ok(d) if d.ended + d.judged + d.graded + d.unrewarded > 0 => {
                            settled = false;
                            eprintln!(
                                "sessions {scope}: {} ended idle, {} judged, {} graded by request, \
                                 {} judge's rewards dropped that their verdicts no longer gave",
                                d.ended, d.judged, d.graded, d.unrewarded
                            )
                        }
                        Ok(_) => {}
                        Err(e) => {
                            settled = false;
                            eprintln!("sessions {scope}: {e:#}")
                        }
                    }
                    // People's profiles due a fold: a day since the last, or a note it cites gone.
                    match crate::profile::sweep(&store, &scope, st.fixed()).await {
                        Ok(0) => {}
                        Ok(_) => settled = false,
                        Err(e) => {
                            settled = false;
                            eprintln!("profile {scope}: {e:#}");
                        }
                    }
                    // People's own advice, right after their sessions, where the scope learns advice and asks for
                    // it sooner: in the background, so the sweep never waits on the learning model.
                    let env = crate::advice::personal_runs_from_env();
                    let sooner = match &dir {
                        Some(d) => d.advice_personal_runs(&scope, env),
                        None => env,
                    };
                    if let Some(cx) = learn.as_ref().filter(|_| sooner.is_some())
                        && ((st.fixed() && scope == st.scope)
                            || dir.as_ref().is_some_and(|d| d.learns_advice(&scope)))
                    {
                        let (store, scope, cx) = (store.clone(), scope.clone(), cx.clone());
                        st.background("advice_personal", async move {
                            let soon = crate::advice_loop::personal_soon(&store, &scope, &cx);
                            match crate::log_org::with(scope.org_name(), soon).await {
                                Ok(0) => {}
                                Ok(n) => eprintln!(
                                    "advice {scope}: learned {n} people's own advice after their sessions (a note of \
                                     theirs written)"
                                ),
                                Err(e) => eprintln!("advice {scope}: own advice after sessions: {e:#}"),
                            }
                        });
                    }
                    // What the retired notes dream wrote (`crate::notes_dream`): forgotten, once a process.
                    crate::notes_dream::sweep(&store, &scope);
                    // What the scope holds twice and is no one's content (`crate::prune`): planned once a day.
                    crate::prune::sweep(&store, &scope);
                    drop(_org);
                    if settled {
                        walk.settled(&scope);
                    }
                }
            }
        });
    }
    // The weekly digest (`crate::digest`): last week's, from Monday at `AMPUP_MEMORY_DIGEST_HOUR` (UTC), sent by the
    // writer lease's holder alone and recorded per person, so each goes once. Checked every
    // `AMPUP_MEMORY_DIGEST_CHECK_SECS` (900).
    // Speech to text for recordings people add (`crate::transcribe`): said once here, so a switch turned on without
    // its key is seen at start rather than at the first upload.
    match &*crate::transcribe::TRANSCRIBER {
        Ok(None) => {}
        Ok(Some(_)) => eprintln!("transcription is on: recordings added to memory are transcribed"),
        Err(why) => eprintln!("transcription is off: {why}"),
    }
    match crate::digest::Sender::from_env() {
        Err(why) => eprintln!("weekly digest is off: {why}"),
        Ok(sender) => {
            let every = std::env::var("AMPUP_MEMORY_DIGEST_CHECK_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .map_or(Duration::from_secs(900), |s: u64| {
                    Duration::from_secs(s.max(5))
                });
            eprintln!(
                "weekly digest: last week's from Mondays at {:02}:00 UTC, by {}",
                crate::digest::hour(),
                sender.mailer.provider()
            );
            let st = state.clone();
            state.background("digest", async move {
                let mut walk = ScopeWalk::default();
                let mut done = std::collections::BTreeSet::new();
                // The last week whose leftover sends this server gave up, once its day of sending was over.
                let mut closed = None;
                loop {
                    tokio::time::sleep(every).await;
                    if !st.writer.holds() {
                        continue;
                    }
                    let now = crate::now_micros();
                    let Some(week) = crate::digest::due(now) else {
                        // Outside the day of sending: what is left unsent of the weeks before is given up, once
                        // after each such day (and once when this server starts outside one).
                        let last = crate::digest::last_closed(now);
                        if closed != Some(last) {
                            let store = st.writing_store();
                            match digest_give_up(&st, &store, &mut walk, now).await {
                                Ok(()) => closed = Some(last),
                                Err(e) => eprintln!("digest {}: {e:#}", last.label()),
                            }
                        }
                        continue;
                    };
                    let store = st.writing_store();
                    if let Err(e) =
                        digest_round(&st, &store, &sender, week, &mut walk, &mut done).await
                    {
                        eprintln!("digest {}: {e:#}", week.label());
                    }
                }
            });
        }
    }
    let bg = state.clone();
    // Index updates run in the background, the first one right away: after an index layout
    // change that is a full rebuild (minutes at 100k facts), and until it lands search reads
    // the facts table directly, keyword only, rather than the port staying closed.
    // Engine extraction (`AMPUP_MEMORY_EXTRACT`, by default Claude Haiku 5.5 on OpenRouter): what a scope schema's
    // `extract` section names turns into facts within a few seconds, read by the model once per episode; the rest
    // too, goal-blind, where that is on.
    let extractor = crate::extract::Extractor::from_env()?;
    if extractor.is_none() {
        let off =
            std::env::var("AMPUP_MEMORY_EXTRACT").is_ok_and(|v| v.eq_ignore_ascii_case("off"));
        eprintln!(
            "{}: nothing is extracted",
            if off {
                "extraction is off (AMPUP_MEMORY_EXTRACT=off)"
            } else {
                "no extraction model (OPENROUTER_API_KEY, AMPUP_MEMORY_LLM, or AMPUP_MEMORY_EXTRACT)"
            }
        );
    }
    if let Some(ex) = extractor {
        let st = state.clone();
        let every = std::env::var("AMPUP_MEMORY_EXTRACT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map_or(Duration::from_secs(5), Duration::from_secs);
        eprintln!(
            "extracting facts with {}{} where a scope's schema extracts{}",
            ex.id(),
            if ex.batched() {
                " through OpenRouter's Batch API"
            } else {
                ""
            },
            if crate::extract::goal_blind() {
                ", and goal-blind for the rest"
            } else {
                " (AMPUP_MEMORY_EXTRACT_GOAL_BLIND=1: the rest too)"
            }
        );
        let agg = summariser(&ex);
        let pass = aggregate_every()?;
        let parallel = background_parallel()?;
        // Scopes whose last extraction round found nothing left to read: only these are summarised, so a summary
        // never covers half of what's being read.
        let settled: Arc<std::sync::Mutex<std::collections::BTreeSet<Scope>>> = Default::default();
        // What the goals' facts add up to, for subjects with a full batch or a long wait: a loop of its own, so a
        // long summarising pass never holds up the next episodes' extraction. A scope is summarised once an hour
        // (`AMPUP_MEMORY_AGGREGATE_SECS`), once its extraction has caught up: each subject's summary is a paid model
        // call per audience, so a failed one waits for the next pass rather than being asked again every few
        // seconds. Checked every minute, so a restart summarises soon after rather than an hour later; what ran
        // in the last hour isn't due again (each subject's last run is in the store). A reader's `get_brief`
        // with `refresh` summarises one subject now.
        let ast = state.clone();
        let ready = settled.clone();
        state.background("aggregate", async move {
            // A subject's summary waits for a full batch or a long wait (an hour unless its schema says); what an
            // aging out of retention takes away is summarised again at the hourly pass.
            let mut walk = ScopeWalk::waiting(Duration::from_secs(26 * 3600))
                .rechecked(Duration::from_secs(3600));
            let mut last: std::collections::HashMap<Scope, std::time::Instant> = Default::default();
            loop {
                tokio::time::sleep(every.max(Duration::from_secs(60)).min(pass)).await;
                if !ast.writer.holds() {
                    continue;
                }
                let store = ast.writing_store();
                let lease = &ast.writer;
                let scopes: Vec<Scope> = {
                    let all = walk.next(&ast, &store).await;
                    let ready = ready.lock().unwrap();
                    all.into_iter()
                        .filter(|s| ready.contains(s))
                        .filter(|s| last.get(s).is_none_or(|t| t.elapsed() >= pass))
                        .collect()
                };
                for s in &scopes {
                    last.insert(s.clone(), std::time::Instant::now());
                }
                let (agg, store) = (&agg, &store);
                use futures::StreamExt;
                // A scope a reader's refresh is summarising is skipped, not waited on (a refresh can be
                // several model calls long, holding a slot the other scopes need), and tried at the next tick.
                // Each scope either busy (tried again at the next tick) or gone over, with whether nothing was left.
                let done: Vec<Result<(Scope, bool), Scope>> = futures::stream::iter(scopes)
                    .map(|scope| async move {
                        if !lease.holds() {
                            return Err(scope);
                        }
                        // Not while its org may ask no model (`crate::limits`): summarised at a later pass.
                        if crate::limits::paused(scope.org_name()) {
                            return Err(scope);
                        }
                        let mut quiet = true;
                        let org = scope.org_name().map(String::from);
                        // What enough people each said in their own memory, shared with everyone in it.
                        if crate::keep::on()
                            && let Err(e) = crate::log_org::with(
                                org.as_deref(),
                                crate::keep::share(store, &scope, agg),
                            )
                            .await
                        {
                            quiet = false;
                            eprintln!("sharing what people said in {scope} failed: {e:#}");
                        }
                        // The facts of shared predicates enough people's own memories show, as the org's, where
                        // its admins turned `share_facts` on (`crate::facts_share`); those fewer people back end.
                        if let Err(e) = crate::log_org::with(
                            org.as_deref(),
                            crate::facts_share::share(store, &scope, agg),
                        )
                        .await
                        {
                            quiet = false;
                            eprintln!(
                                "sharing facts people's memories show in {scope} failed: {e:#}"
                            );
                        }
                        let due = crate::aggregate::When::Due;
                        let run = crate::aggregate::run_unless_running(
                            store, &scope, agg, due, None, None,
                        );
                        match crate::log_org::with(org.as_deref(), run).await {
                            None => return Err(scope),
                            Some(Ok(r)) if r.subjects + r.failed > 0 => {
                                quiet = false;
                                eprintln!(
                                    "aggregated {scope}: {} subjects, {} rows, {} failed",
                                    r.subjects, r.rows, r.failed
                                )
                            }
                            Some(Ok(_)) => {}
                            Some(Err(e)) => {
                                quiet = false;
                                eprintln!("aggregation of {scope} failed: {e:#}")
                            }
                        }
                        Ok((scope, quiet))
                    })
                    .buffer_unordered(parallel)
                    .collect()
                    .await;
                for d in done {
                    match d {
                        Err(busy) => {
                            last.remove(&busy);
                        }
                        Ok((s, true)) => walk.settled(&s),
                        Ok(_) => {}
                    }
                }
            }
        });
        // Dreaming (`crate::dream`): off unless AMPUP_MEMORY_DREAM_ON names the scopes. Each hour, a scope it names
        // whose extraction has caught up releases what its dreams rest on that is gone, and once a day
        // (`AMPUP_MEMORY_DREAM_SECS`), when 200 new facts wait (`AMPUP_MEMORY_DREAM_FACTS`), gets a pass within its budget
        // of model calls (`AMPUP_MEMORY_DREAM_CALLS`, `AMPUP_MEMORY_DREAM_PARALLEL` at a time). The nightly maintenance window's dream step runs the same step
        // (`maintenance::dream_step`); the gate is the dreamer's last pass in the ledger, so the two share it.
        match (
            if crate::dream::internal_scheduler()? {
                crate::dream::On::from_env()
            } else {
                None
            },
            crate::extract::Extractor::dream_from_env()?,
        ) {
            (None, _) => {}
            (Some(_), None) => eprintln!("dreaming is off: AMPUP_MEMORY_DREAM=off"),
            (Some(on), Some(dx)) => {
                let gate = crate::dream::Gate::from_env()?;
                eprintln!(
                    "dreaming with {} on {on}: a pass at most every {}s once {} new facts wait, {} model calls each",
                    crate::dream::dreamer(&dx),
                    gate.every.as_secs(),
                    gate.facts,
                    gate.budget.calls
                );
                let dst = state.clone();
                let ready = settled.clone();
                state.background("dream", async move {
                    // A pass waits for its gate after the scope's last change; what an aging out of retention takes
                    // from under a dream is let go at the hourly look.
                    let mut walk = ScopeWalk::waiting(gate.every + Duration::from_secs(3600))
                        .rechecked(Duration::from_secs(3600));
                    loop {
                        tokio::time::sleep(Duration::from_secs(3600).min(gate.every)).await;
                        if !dst.writer.holds() {
                            continue;
                        }
                        let store = dst.writing_store();
                        let scopes: Vec<Scope> = {
                            let all = walk.next(&dst, &store).await;
                            let ready = ready.lock().unwrap();
                            all.into_iter()
                                .filter(|s| on.covers(s) && ready.contains(s))
                                .collect()
                        };
                        // One scope at a time: a pass is a few model calls, once a day.
                        for scope in scopes {
                            if !dst.writer.holds() {
                                break;
                            }
                            if crate::limits::paused(scope.org_name()) {
                                continue;
                            }
                            // After interactive reads under way, a while at most (`crate::priority`).
                            crate::priority::pause_for_reads().await;
                            let tick = crate::dream::tick(&store, &scope, &dx, &gate);
                            match crate::log_org::with(scope.org_name(), tick).await {
                                Ok(r) => {
                                    if r.skipped && r.released == 0 {
                                        walk.settled(&scope);
                                    }
                                    if !r.skipped || r.released > 0 {
                                        eprintln!(
                                            "dreamed over {scope}: {} new facts, {} calls ({} failed, {} left), {} \
                                             ended, {} linked, {} aliases, {} refused, {} released",
                                            r.new_facts,
                                            r.calls,
                                            r.failed,
                                            r.left,
                                            r.ended,
                                            r.linked,
                                            r.aliased,
                                            r.refused,
                                            r.released
                                        );
                                    }
                                }
                                Err(e) => eprintln!("dreaming over {scope} failed: {e:#}"),
                            }
                        }
                    }
                });
            }
        }
        // What a person just added in Studio (`/learn`), read at once (`crate::extract::run_added`), for its
        // receipt: not when the round below next reaches its scope, which waits for every scope's backlog. The
        // server that took it says so in the ledger (`crate::extract::ADDED_WAKE`), so the one that extracts finds
        // it whichever server took it (one that only serves extracts nothing), within seconds, and at once when it
        // was this one ([`learn::WAKE`]).
        {
            let (st, lst, ex) = (state.clone(), state.clone(), ex.clone());
            lst.background("added_poll", async move {
                let mut walk = ScopeWalk::default();
                let mut scopes: Vec<Scope> = vec![];
                // A few minutes back: what was added just before this server took the lease.
                let mut since = crate::now_micros() - 300_000_000;
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(ADDED_POLL) => {}
                        _ = learn::WAKE.notified() => {}
                    }
                    if !st.writer.holds() {
                        continue;
                    }
                    let store = st.writing_store();
                    // Fresh: another server wrote it, which this one's cached ledger may not show yet.
                    store.invalidate(crate::SYSTEM_NS, "ledger");
                    let added = match store.committed_by(crate::extract::ADDED_WAKE, since).await {
                        Ok((added, newest)) => {
                            since = newest;
                            added
                        }
                        Err(e) => {
                            eprintln!("learn: the ledger couldn't be read: {e:#}");
                            continue;
                        }
                    };
                    if added.is_empty() {
                        continue;
                    }
                    if added
                        .iter()
                        .any(|ns| !scopes.iter().any(|s| s.namespace() == *ns))
                    {
                        scopes = walk.next(&st, &store).await;
                    }
                    let dir = crate::people::directory::Directory::load(&store).await.ok();
                    for scope in scopes.iter().filter(|s| added.contains(&s.namespace())) {
                        // An org that may ask no model now (`crate::limits`): the extraction round reads it later.
                        if !cell::mine(scope)
                            || !st.writer.holds()
                            || crate::limits::paused(scope.org_name())
                        {
                            continue;
                        }
                        let ex = match dir.as_ref().and_then(|d| d.model(scope, |s| s.extract_model.as_ref())) {
                            Some(m) => ex.with_model(&m),
                            None => ex.clone(),
                        };
                        let asked = std::time::Instant::now();
                        // After a round reading this scope, if one is: they would read the same episodes.
                        let _turn = crate::extract::turn(scope).await;
                        store.invalidate(&scope.namespace(), crate::EPISODES);
                        let read = crate::extract::run_added(&store, scope, &ex, 50);
                        match crate::log_org::with(scope.org_name(), read).await {
                            Ok(r) if r.episodes + r.failed > 0 => eprintln!(
                                "extracted what was added to {scope} in {:.1}s: {} episodes, {} facts ({}), {} ended, {} failed",
                                asked.elapsed().as_secs_f64(), r.episodes, r.facts, r.dropped(), r.closed, r.failed
                            ),
                            Ok(_) => {}
                            Err(e) => eprintln!("extraction of what was added to {scope} failed: {e:#}"),
                        }
                    }
                }
            });
        }
        let ext = state.clone();
        ext.background("extract", async move {
            // While the API is down (every call this round failed for want of it), wait twice as long
            // each round, up to five minutes, rather than asking it about every episode every few seconds.
            let mut wait = every;
            let mut walk = ScopeWalk::default();
            loop {
                tokio::time::sleep(wait).await;
                if !st.writer.holds() {
                    continue;
                }
                let store = st.writing_store();
                let scopes = walk.next(&st, &store).await;
                let dir = crate::people::directory::Directory::load(&store).await.ok();
                let (ex, store, dir, settled, lease) = (&ex, &store, &dir, &settled, &st.writer);
                // A few scopes at a time, each with its own budget of episodes per round: an org with a
                // backlog holds one slot while the others go on in the rest.
                use futures::StreamExt;
                // Each scope's round, and whether it found nothing left to read there.
                let done: Vec<(usize, usize, usize, Option<Scope>)> = futures::stream::iter(scopes)
                    .map(|scope| async move {
                        let (mut read, mut down, mut waiting) = (0, 0, 0);
                        if !lease.holds() {
                            return (read, down, waiting, None);
                        }
                        // Its org past its model allowance or its expiry (`crate::limits`): its episodes wait,
                        // unread and not given up, for the month to turn or the allowance to be raised.
                        if crate::limits::paused(scope.org_name()) {
                            return (read, down, waiting, None);
                        }
                        // What was just added there is being read: this round comes back to it next time.
                        let Some(_turn) = crate::extract::try_turn(&scope) else {
                            return (read, down, waiting, None);
                        };
                        let mut quiet = true;
                        // The org's (or team's) extraction model, where the operator chose one.
                        let ex = &match dir.as_ref().and_then(|d| d.model(&scope, |s| s.extract_model.as_ref())) {
                            Some(m) => ex.with_model(&m),
                            None => ex.clone(),
                        };
                        settled.lock().unwrap().remove(&scope);
                        let round = crate::extract::run(store, &scope, ex, 200);
                        let round = crate::log_org::with(scope.org_name(), round).await;
                        if !round.as_ref().is_ok_and(|r| r.episodes > 0) {
                            settled.lock().unwrap().insert(scope.clone());
                        }
                        match round {
                            Ok(r) => {
                                if r.episodes + r.failed > 0 {
                                    quiet = false;
                                    // Facts found and every one refused: an error, not a quiet round.
                                    eprintln!(
                                        "{}extracted {scope}: {} episodes, {} facts ({}), {} ended, {} in conflict, {} failed ({} with the API down)",
                                        if r.facts == 0 && r.refused > 0 { "ERROR " } else { "" },
                                        r.episodes, r.facts, r.dropped(), r.closed, r.conflicts, r.failed, r.unavailable
                                    );
                                }
                                // Labelled by an org the directory holds, else `-`, and refusals by why (a drop's
                                // code, one of a set the engine names).
                                let org = scope
                                    .org_name()
                                    .filter(|o| dir.as_ref().is_some_and(|d| d.orgs.contains_key(*o)));
                                if r.facts > 0 {
                                    crate::extract::EXTRACTED_FACTS
                                        .with_label_values(&[org.unwrap_or("-")])
                                        .inc_by(r.facts as u64);
                                }
                                if r.refused > 0 {
                                    for (reason, n) in &r.refused_by {
                                        crate::extract::REFUSED_FACTS
                                            .with_label_values(&[org.unwrap_or("-"), reason])
                                            .inc_by(*n as u64);
                                    }
                                }
                                read += r.episodes;
                                down += r.unavailable;
                                waiting += r.episodes + r.failed;
                            }
                            Err(e) => {
                                quiet = false;
                                eprintln!("extraction of {scope} failed: {e:#}")
                            }
                        }
                        // Its sessions' own branches, where its org gives each session one.
                        if scope.org_name().is_some_and(|o| {
                            dir.as_ref().is_some_and(|d| d.session_branches(o))
                        }) {
                            let tend = crate::sessions::tend_branches(store, &scope, ex);
                            match crate::log_org::with(scope.org_name(), tend).await {
                                Ok(t) => {
                                    if t.extracted > 0 || !t.merged.is_empty() {
                                        quiet = false;
                                        eprintln!(
                                            "session branches of {scope}: {} episodes extracted, merged {:?}",
                                            t.extracted, t.merged
                                        );
                                    }
                                    read += t.extracted;
                                }
                                Err(e) => {
                                    quiet = false;
                                    eprintln!("session branches of {scope} failed: {e:#}")
                                }
                            }
                        }
                        (read, down, waiting, quiet.then_some(scope))
                    })
                    .buffer_unordered(parallel)
                    .collect()
                    .await;
                for (_, _, _, s) in &done {
                    if let Some(s) = s {
                        walk.settled(s);
                    }
                }
                let (read, down, waiting) =
                    done.iter().fold((0, 0, 0), |(r, d, w), (r2, d2, w2, _)| {
                        (r + r2, d + d2, w + w2)
                    });
                crate::metrics::EXTRACTION_BACKLOG.set(waiting as i64);
                wait = if down > 0 && read == 0 {
                    (wait * 2).min(Duration::from_secs(300).max(every))
                } else {
                    every
                };
            }
        });
    }
    // AIP (`crate::compile`), which subsumes corpus-to-skill: a scope's skills and their AIP graphs follow its
    // compile sources as they come in, compiled once per episode. Only where a scope has compile sources (its
    // org's or team's `compile_sources`, else `AMPUP_MEMORY_COMPILE_SOURCES`); `AMPUP_MEMORY_COMPILE=off` turns it off
    // for the server.
    if let Some(cx) = crate::extract::Extractor::compile_from_env()? {
        let st = state.clone();
        let every = std::env::var("AMPUP_MEMORY_COMPILE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map_or(Duration::from_secs(60), Duration::from_secs);
        eprintln!(
            "compiling skill libraries and AIP graphs with {}{}{}, where a scope has compile sources",
            cx.model(),
            std::env::var("AMPUP_MEMORY_AIP_MODEL")
                .ok()
                .filter(|m| !m.trim().is_empty())
                .map_or(String::new(), |m| format!(
                    " (AIP graphs with {})",
                    m.trim()
                )),
            if cx.batched() {
                " through OpenRouter's Batch API"
            } else {
                ""
            }
        );
        let cst = state.clone();
        cst.background("compile", async move {
            let mut wait = every;
            let mut walk = ScopeWalk::default();
            loop {
                tokio::time::sleep(wait).await;
                if !st.writer.holds() {
                    continue;
                }
                let store = st.writing_store();
                let scopes = walk.next(&st, &store).await;
                // Where a scope has compile sources, but where an org's or a team's admins turned compiling off
                // (`set_settings`). A scope the directory doesn't hold (a `serve --local` server's own) takes
                // the server's `AMPUP_MEMORY_COMPILE_SOURCES`.
                let dir = crate::people::directory::Directory::load(&store).await.ok();
                let scopes: Vec<(Scope, Vec<String>)> = scopes
                    .into_iter()
                    .filter(|s| dir.as_ref().is_some_and(|d| d.compiles(s)))
                    .map(|s| {
                        let sources = crate::compile::sources_for(dir.as_ref(), &s);
                        (s, sources)
                    })
                    .filter(|(_, sources)| !sources.is_empty())
                    .collect();
                let (mut read, mut down) = (0, 0);
                for (scope, sources) in scopes {
                    if !st.writer.holds() {
                        break;
                    }
                    // Not while its org may ask no model (`crate::limits`): its sources wait.
                    if crate::limits::paused(scope.org_name()) {
                        continue;
                    }
                    let _org = LogOrg::of(&scope);
                    let mut quiet = true;
                    // The org's (or team's) models, where the operator chose them (`set_settings`).
                    let cx = crate::compile::scoped_models(&cx, dir.as_ref(), &scope);
                    // Its batch size and what its sources are, where its admins said (`set_settings`): a group
                    // of sources per prompt.
                    for (sources, opts) in crate::compile::plan(dir.as_ref(), &scope, &sources) {
                        let id = crate::compile::compiler_id_with(&sources, &cx, &opts);
                        match crate::compile::run_with(
                            &store,
                            &scope,
                            crate::MAIN,
                            &sources,
                            &cx,
                            &opts,
                            100,
                        )
                        .await
                        {
                            Ok(r) => {
                                if r.episodes + r.failed > 0 {
                                    quiet = false;
                                    eprintln!(
                                        "compiled {scope} ({} as {id}): {} sources, {} skills ({} candidates), {} AIP graphs ({} dropped), {} failed ({} with the API down)",
                                        sources.join(","),
                                        r.episodes,
                                        r.skills,
                                        r.candidates,
                                        r.aip,
                                        r.dropped,
                                        r.failed,
                                        r.unavailable
                                    );
                                }
                                read += r.episodes;
                                down += r.unavailable;
                            }
                            Err(e) => {
                                quiet = false;
                                eprintln!("compiling {scope} failed: {e:#}")
                            }
                        }
                    }
                    if quiet {
                        walk.settled(&scope);
                    }
                }
                wait = if down > 0 && read == 0 {
                    (wait * 2).min(Duration::from_secs(600).max(every))
                } else {
                    every
                };
            }
        });
    }
    // Advice that learns itself (`crate::advice_loop`): runs nobody rewarded are judged, and advice is learned
    // once enough rewarded runs are new. It reads every recorder's traces, so only where an org's or a team's
    // admins turned it on (`set_settings {advice}`), and in the own scope of a server that identifies no one,
    // whose operator owns every trace there: its one caller's, and those of each person a request named in
    // `x-memstore-as` (operator trust), every one of which it learns from. Unless `AMPUP_MEMORY_ADVICE_LEARN=off`.
    if crate::advice_loop::enabled()
        && let Some(cx) = crate::extract::Extractor::advice_from_env()?
    {
        let st = state.clone();
        let every = crate::advice_loop::every();
        // Runs nobody rewarded are judged by the small judge model, not the learning one.
        let judge = crate::extract::Extractor::judge_from_env().unwrap_or_else(|e| {
            eprintln!("runs aren't judged: {e:#}");
            None
        });
        eprintln!(
            "learning advice from runs with {} every {}s where it's turned on{}",
            cx.model(),
            every.as_secs(),
            if st.fixed() {
                format!(" (here: {})", st.scope)
            } else {
                String::new()
            }
        );
        let lst = state.clone();
        lst.background("runs", async move {
            let mut wait = every;
            // Runs nobody rewarded wait a while before the judge reads them.
            let mut walk = ScopeWalk::waiting(Duration::from_secs(26 * 3600));
            let mut tried: HashMap<Scope, std::collections::BTreeSet<String>> = HashMap::new();
            loop {
                tokio::time::sleep(wait).await;
                if !st.writer.holds() {
                    continue;
                }
                let store = st.writing_store();
                let scopes = walk.next(&st, &store).await;
                let dir = crate::people::directory::Directory::load(&store).await.ok();
                let scopes = scopes.into_iter().filter(|s| {
                    (st.fixed() && *s == st.scope)
                        || dir.as_ref().is_some_and(|d| d.learns_advice(s))
                });
                let (mut answered, mut down) = (false, false);
                for scope in scopes {
                    if !st.writer.holds() {
                        break;
                    }
                    // Not while its org may ask no model (`crate::limits`): its runs wait.
                    if crate::limits::paused(scope.org_name()) {
                        continue;
                    }
                    // The admin op may be learning here already: this round leaves the scope to it.
                    let Some(_claim) = crate::advice_loop::claim(&scope) else {
                        continue;
                    };
                    let _org = LogOrg::of(&scope);
                    let tried = tried.entry(scope.clone()).or_default();
                    match crate::advice_loop::round(&store, &scope, &cx, judge.as_ref(), tried)
                        .await
                    {
                        Ok(r) => {
                            if r.did() {
                                eprintln!("advice {scope}: {}", json!(r));
                            }
                            answered |= r.answered();
                            down |= r.unavailable();
                            if !r.did() && !r.unavailable() {
                                walk.settled(&scope);
                            }
                        }
                        Err(e) => eprintln!("advice {scope}: failed: {e:#}"),
                    }
                }
                // While the API is down, twice as long each round, up to an hour.
                wait = if down && !answered {
                    (wait * 2).min(Duration::from_secs(3600).max(every))
                } else {
                    every
                };
            }
        });
    }
    // Advice's admin ops queued by servers that don't do the background writing (`crate::advice_requests`): applied
    // here while this server holds the writer lease, in the scopes the ledger says a request was queued in.
    {
        let st = state.clone();
        let lst = state.clone();
        lst.background("advice_requests", async move {
            let every = crate::advice_requests::every();
            let mut walk = ScopeWalk::default();
            let mut scopes: Vec<Scope> = vec![];
            // From the ledger's start: a request queued while no server held the lease is applied by the next one.
            let mut since = 0;
            // Whether this server, since it last took the lease, has gone over the learns left saying they are under
            // way (`crate::advice_loop::clear_interrupted`).
            let mut swept = false;
            let mut sweep_walk = ScopeWalk::default();
            loop {
                tokio::time::sleep(every).await;
                if !st.writer.holds() {
                    swept = false;
                    continue;
                }
                let store = st.writing_store();
                // Once each time this server takes the lease (its last holder may have stopped mid-learn), and for
                // any learn here whose end wasn't written.
                if !swept || !crate::advice_loop::unsaid().is_empty() {
                    let all = !swept;
                    if clear_interrupted_learns(&st, &store, &mut sweep_walk, all).await && all {
                        swept = true;
                    }
                }
                let (asked, newest) =
                    match crate::advice_requests::queued_since(&store, since).await {
                        Ok(q) => q,
                        Err(e) => {
                            eprintln!("advice requests: the ledger couldn't be read: {e:#}");
                            continue;
                        }
                    };
                if asked.is_empty() {
                    continue;
                }
                if asked
                    .iter()
                    .any(|ns| !scopes.iter().any(|s| s.namespace() == *ns))
                {
                    scopes = walk.next(&st, &store).await;
                }
                let mut all = true;
                for scope in scopes.iter().filter(|s| asked.contains(&s.namespace())) {
                    if !cell::mine(scope) {
                        continue;
                    }
                    // Its org may ask no model now (`crate::limits`): its requests wait, queued.
                    if crate::limits::paused(scope.org_name()) {
                        all = false;
                        continue;
                    }
                    let _org = LogOrg::of(scope);
                    // A learn already running here (the timer's, or the admin op's on this server) goes first.
                    let Some(_claim) = crate::advice_loop::claim(scope) else {
                        all = false;
                        continue;
                    };
                    all &= apply_advice_requests(&st, &store, scope).await;
                }
                if all {
                    since = newest;
                }
            }
        });
    }
    // Owner reviews a decisions model decides (`crate::auto_review`), in every org unless its admins turned it off
    // (`auto_review`). Without a decisions model nothing is decided: proposals wait for their owners.
    match crate::decide::Decider::from_env() {
        Ok(Some(d)) => {
            let st = state.clone();
            let every = crate::auto_review::every();
            eprintln!(
                "deciding owner reviews with {} every {}s where it's turned on",
                d.model(),
                every.as_secs()
            );
            let lst = state.clone();
            lst.background("auto_review", async move {
                // What it decides comes with commits (proposals, main moving under a held one): nothing waits on a
                // timer.
                let mut walk = ScopeWalk::default();
                let mut asked: HashMap<Scope, std::collections::HashSet<(String, String)>> =
                    HashMap::new();
                loop {
                    tokio::time::sleep(every).await;
                    if !st.writer.holds() {
                        continue;
                    }
                    let store = st.writing_store();
                    let Ok(dir) = crate::people::directory::Directory::load(&store).await else {
                        continue;
                    };
                    let scopes = walk.next(&st, &store).await;
                    for scope in scopes
                        .into_iter()
                        .filter(|s| s.org_name().is_some_and(|o| dir.auto_review(o)))
                    {
                        if !st.writer.holds() {
                            break;
                        }
                        if crate::limits::paused(scope.org_name()) {
                            continue;
                        }
                        let asked = asked.entry(scope.clone()).or_default();
                        let round = crate::auto_review::round(&store, &scope, &d, asked);
                        match crate::log_org::with(scope.org_name(), round).await {
                            Ok(r) if r.approved + r.rejected + r.unanswered + r.renewed > 0 => {
                                eprintln!("auto review {scope}: {r:?}")
                            }
                            Ok(_) => walk.settled(&scope),
                            Err(e) => eprintln!("auto review {scope}: failed: {e:#}"),
                        }
                    }
                }
            });
        }
        Ok(None) => {}
        Err(e) => eprintln!("owner reviews aren't decided by a model: {e:#}"),
    }
    // Skills reviewed by the learning model (`crate::skill_review`), in every org unless its admins turned it off
    // (`skill_review`): each skill with new evidence since its last review (sessions that used it, a failure, a vote
    // against it, its file changed) gets a revision proposed, at most once a day a skill. Without a learning model
    // nothing is reviewed.
    match crate::extract::Extractor::advice_from_env() {
        Ok(Some(cx)) => {
            let st = state.clone();
            let every = crate::skill_review::every();
            eprintln!(
                "reviewing skills with {} every {}s where it's turned on",
                cx.model(),
                every.as_secs()
            );
            let lst = state.clone();
            lst.background("skill_review", async move {
                // What makes a skill due comes with time (sessions end, votes are given), not only with a scope's
                // writes: a scope is gone over until it has stood a day (each 10 minutes while nothing is due), and
                // one whose review failed (the model's API down) is gone over again the next round.
                let mut walk = ScopeWalk::waiting(Duration::from_secs(26 * 3600))
                    .every(Duration::from_secs(600))
                    .rechecked(Duration::from_secs(3600));
                loop {
                    tokio::time::sleep(every).await;
                    if !st.writer.holds() {
                        continue;
                    }
                    let store = st.writing_store();
                    let dir = crate::people::directory::Directory::load(&store).await.ok();
                    for scope in walk.next(&st, &store).await {
                        if !st.writer.holds() {
                            break;
                        }
                        let on = (st.fixed() && scope == st.scope)
                            || scope
                                .org_name()
                                .is_some_and(|o| dir.as_ref().is_some_and(|d| d.skill_review(o)));
                        if !on || crate::limits::paused(scope.org_name()) {
                            continue;
                        }
                        // What happened after a skill was used is read only where the scope learns from sessions.
                        let excerpts = crate::advice_loop::judging()
                            && ((st.fixed() && scope == st.scope)
                                || dir.as_ref().is_some_and(|d| d.learns_advice(&scope)));
                        let round = crate::skill_review::round(&store, &scope, &cx, excerpts);
                        match crate::log_org::with(scope.org_name(), round).await {
                            Ok(r) if r.due > 0 => eprintln!("skill review {scope}: {r:?}"),
                            Ok(_) => walk.settled(&scope),
                            Err(e) => eprintln!("skill review {scope}: failed: {e:#}"),
                        }
                    }
                }
            });
        }
        Ok(None) => {}
        Err(e) => eprintln!("skills aren't reviewed: {e:#}"),
    }
    // Table maintenance (`Store::maintain_over`): every commit adds an Iceberg snapshot to its table's
    // metadata, and past the catalog's limit on metadata size every write fails, so old snapshots are
    // expired on a timer: a first round a minute after start, then every `AMPUP_MEMORY_MAINTAIN_SECS`
    // (default 600; 0: never), keeping the newest `AMPUP_MEMORY_MAINTAIN_KEEP` (default 10) of a table that
    // holds twice that. Each round also reads the ledger's status for its metrics. Nothing is rewritten here: the
    // ledger's and each scope's summaries' compaction run in the nightly maintenance window (`maintenance`,
    // `AMPUP_MEMORY_MAINTAIN_WINDOW`), which this timer's rounds open; the directory's also during the day
    // (`compaction::watch_directory`), each scope's facts' tail (`compaction::watch_facts_tail`), and a scope's tables
    // that no read's state is made from (`compaction::watch_scopes`).
    let compact = compaction::Config::from_env()?;
    let window = maintenance::Config::from_env()?;
    let every = std::env::var("AMPUP_MEMORY_MAINTAIN_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600u64);
    // Expiring snapshots and compacting are background writes, which a `serve` server leaves to its cell's worker:
    // both doing the rounds doubled the catalog reads, and the catalog throttles a burst (BigLake's per-minute
    // read quota, spent when a deploy restarts every pod at once).
    if every > 0 && state.role != Role::Serve {
        let keep = std::env::var("AMPUP_MEMORY_MAINTAIN_KEEP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10usize)
            .max(1);
        let st = state.clone();
        tokio::spawn(crate::loads::by("maintenance", async move {
            // The first round once the warm-up is done (it reads the same tables), and then after a random part
            // of a round's interval, at most five minutes: servers restarted together don't all read every table
            // in the same minute.
            while !st.ready.load(std::sync::atomic::Ordering::Acquire) {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            let spread = every.min(300);
            let mut wait =
                Duration::from_secs((uuid::Uuid::new_v4().as_u128() % (spread as u128 + 1)) as u64);
            eprintln!(
                "table maintenance: first round in {}s, then every {every}s",
                wait.as_secs()
            );
            let mut walk = ScopeWalk::default();
            loop {
                tokio::time::sleep(wait).await;
                wait = Duration::from_secs(every);
                let store = st.store.read().unwrap().clone();
                // The system tables are the catalog's: once a round, by the default cell (as the ledger's
                // compaction), not again with every scope.
                let mut system = cell::is_default();
                let scopes = walk.next(&st, &store).await;
                for scope in scopes {
                    // Each scope's round after interactive reads under way, a while at most (`crate::priority`).
                    crate::priority::pause_for_reads().await;
                    let with_system = std::mem::take(&mut system);
                    let maintained = store.maintain_over(&scope, keep, 2 * keep, with_system);
                    match crate::log_org::with(scope.org_name(), maintained).await {
                        Ok(tables) => {
                            for (table, before, after) in tables {
                                if before != after {
                                    eprintln!("maintained {table}: {before} -> {after} snapshots");
                                }
                            }
                            // Snapshots come with commits: none since, none to expire. The system tables are
                            // the round's first scope's to take along, whichever it is.
                            walk.settled(&scope);
                        }
                        Err(e) => eprintln!("maintaining {scope} failed: {e:#}"),
                    }
                }
                // Every scope settled: the system tables still get their round.
                if system {
                    match store.maintain_system(keep, 2 * keep).await {
                        Ok(tables) => {
                            for (table, before, after) in tables {
                                if before != after {
                                    eprintln!("maintained {table}: {before} -> {after} snapshots");
                                }
                            }
                        }
                        Err(e) => eprintln!("maintaining the system tables failed: {e:#}"),
                    }
                }
                compaction::observe(&st, &compact).await;
            }
        }));
        compaction::watch_facts_tail(&state, window.window.clone())?;
        // The window is looked at as often as the rounds run, at least every minute.
        let day_window = window.window.clone();
        maintenance::start(&state, window, Duration::from_secs(every.min(60)));
        compaction::watch_directory(&state, compaction::Config::directory_from_env()?)?;
        compaction::watch_scopes(&state, compaction::Config::day_from_env()?, day_window)?;
    }
    // What the first reads after a start need, loaded now rather than in a caller's request: the ledger every
    // scope's visibility reads (minutes to read cold where it holds thousands of files), the directory, and
    // the served scopes' tables and indexes. A reader arriving meanwhile waits for the same loads, not for
    // loads of its own. `/ready` answers 503 until it is done, so a rolling deploy keeps sending callers to
    // the server before this one meanwhile. What a sign-in needs must have loaded, however long it takes: the
    // directory (who is disabled, read and synced) and the served scope; a failure there is retried and keeps
    // the server unready. The rest (every other scope's tables and indexes) is bounded by
    // `AMPUP_MEMORY_READY_TIMEOUT_SECS`, which counts only slowness: past it the server says it is ready anyway
    // (once the first part has loaded) and the warm-up goes on, since a scope that won't warm (an index being
    // rebuilt, an org with a broken table) must not keep a deploy, or a lone server's restart, from serving.
    // Every index search scores on Lance's one CPU pool: its size is the ceiling on searches scoring at once.
    eprintln!(
        "lance cpu pool: {} threads (LANCE_CPU_THREADS={:?}, LANCE_IO_CORE_RESERVATION={:?})",
        lance_core::utils::tokio::get_num_compute_intensive_cpus(),
        std::env::var("LANCE_CPU_THREADS").ok(),
        std::env::var("LANCE_IO_CORE_RESERVATION").ok()
    );
    {
        let st = state.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let bound = ready_timeout();
            let (needed_tx, needed) = tokio::sync::oneshot::channel();
            let warming = tokio::spawn(crate::loads::by("warm_up", warm_up(st.clone(), needed_tx)));
            // What a sign-in needs, unbounded: a server that can't read who is disabled isn't ready.
            if needed.await.is_err() {
                return; // warm-up stopped (the server is stopping)
            }
            match tokio::time::timeout(bound.saturating_sub(started.elapsed()), warming).await {
                Ok(_) => eprintln!("ready: warmed up in {} ms", started.elapsed().as_millis()),
                Err(_) => eprintln!(
                    "ready WITHOUT a full warm-up: still warming after {}s (AMPUP_MEMORY_READY_TIMEOUT_SECS); \
                     it goes on, and reads load what isn't warm yet",
                    bound.as_secs()
                ),
            }
            st.ready.store(true, std::sync::atomic::Ordering::Release);
            tokio::spawn(crate::loads::by(
                "keep_directory",
                keep_directory_fresh(st.clone()),
            ));
            tokio::spawn(crate::loads::by(
                "keep_fresh",
                keep_tables_fresh(st.clone()),
            ));
            // The lessons its readers asked for, worked out again after a change drops them (`lessons`).
            let lessons_st = st.clone();
            tokio::spawn(crate::loads::by(
                "kept_refresh",
                crate::lessons::again_after_changes(move || {
                    lessons_st.store.read().unwrap().clone()
                }),
            ));
            tokio::spawn(crate::loads::by("keep_warm", keep_warm(st)));
        });
    }
    // What holds memory, every AMPUP_MEMORY_MEMORY_LOG_SECS (default 30, 0 for never): the process (resident,
    // and what the allocator holds against what is live), the store's caches and the search side's.
    let memory_every = std::env::var("AMPUP_MEMORY_MEMORY_LOG_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30u64);
    let gib = |n: usize| format!("{:.2} GiB", n as f64 / (1u64 << 30) as f64);
    let (index_cache, index_metadata) = search::session_budget();
    eprintln!(
        "memory budgets ({}): table cache {}, index cache {} and metadata {}, unindexed parts' embeddings {}",
        crate::metrics::memory_limit().map_or("no memory limit".into(), |l| format!(
            "memory limit {}",
            gib(l as usize)
        )),
        gib(crate::cache_budget()),
        gib(index_cache),
        gib(index_metadata),
        gib(search::flat_budget()),
    );
    // A jump in the memory allocated of `AMPUP_MEMORY_JUMP_MB` (default 1024) or more, with what ran then
    // (`crate::running`); 0 turns it off.
    let jump_mb = std::env::var("AMPUP_MEMORY_JUMP_MB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1024);
    if jump_mb > 0
        && let Some(allocated) = crate::metrics::ALLOCATED.get().copied()
    {
        tokio::spawn(crate::running::watch_jumps(allocated, jump_mb << 20));
    }
    // Past `AMPUP_MEMORY_SHED_HIGH_PERCENT` (default 85) of the memory limit, optional work is shed until memory in use
    // is back under `AMPUP_MEMORY_SHED_LOW_PERCENT` (default 75) (`crate::running::shed`).
    if let Some((high, low)) = crate::running::pressure_marks() {
        eprintln!(
            "memory pressure marks: optional work is shed past {} MB until under {} MB",
            high >> 20,
            low >> 20
        );
        tokio::spawn(crate::running::watch_pressure(
            crate::metrics::memory_for_pressure,
        ));
    }
    // A stall of the async runtime of `AMPUP_MEMORY_STALL_MS` (default 1000) or more, with why and what ran then
    // (`crate::running`); 0 turns it off.
    let stall_ms = std::env::var("AMPUP_MEMORY_STALL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1000);
    if stall_ms > 0 {
        crate::running::watch_stalls(std::time::Duration::from_millis(stall_ms));
    }
    if memory_every > 0 {
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                let store = st.store.read().unwrap().clone();
                // A walk of every buffer held: seconds on a large org, on a thread of its own, never an async worker's.
                let line = tokio::task::spawn_blocking(move || {
                    let line = format!(
                        "memory: {} | store: {} | search: {} | {} | {} | {} | {} | {}, {}",
                        crate::metrics::process_memory(),
                        store.memory_report(),
                        search::memory_report(),
                        crate::qa_log::memory_report(),
                        crate::sessions::memory_report(),
                        crate::advice_route::memory_report(),
                        write_budget::memory_report(),
                        reads::memory_report(),
                        dream_review::memory_report()
                    );
                    // What the holders above add up to, against what is in use: the rest is what no holder names.
                    let sized = crate::metrics::sized_total();
                    match crate::metrics::memory_in_use() {
                        Some(used) => format!(
                            "{line} | sized {} MB of {} MB in use ({} MB not sized)",
                            sized >> 20,
                            used >> 20,
                            used.saturating_sub(sized) >> 20
                        ),
                        None => format!("{line} | sized {} MB", sized >> 20),
                    }
                })
                .await;
                if let Ok(line) = line {
                    eprintln!("{line}");
                }
                tokio::time::sleep(Duration::from_secs(memory_every)).await;
            }
        });
    }
    // What this server spent of the catalog's read quota, and on what, once a minute (`crate::loads`).
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if let Some(r) = crate::loads::report() {
                eprintln!("catalog in the last minute: {r}");
            }
            if let Some(r) = crate::priority::report() {
                eprintln!("in the last minute: {r}");
            }
            let walks = walks_report();
            if !walks.is_empty() {
                eprintln!("background rounds, scopes gone over: {walks}");
            }
        }
    });
    let every = catalog_refresh();
    tokio::spawn(crate::loads::by("catalog_refresh", async move {
        loop {
            if let Err(e) = refresh(&bg).await {
                eprintln!("refresh failed (serving the previous store): {e:#}");
            }
            // Memory freed since (the last index update's reads and writes, tables dropped from the cache) stays
            // in glibc's arenas until trimmed: on one deployment that was 0.9 to 1.4 GB of an 8 GiB pod.
            let _ = tokio::task::spawn_blocking(crate::metrics::trim_allocator).await;
            tokio::time::sleep(every).await;
        }
    }));
    anyhow::ensure!(
        !state.any_scope
            || (state.fixed() && ["127.0.0.1", "localhost", "::1"].contains(&bind.as_str())),
        "AMPUP_MEMORY_SERVE_ANY_SCOPE is for a server that identifies no one and listens on 127.0.0.1 only"
    );
    if let Some(port) = metrics_port {
        // Only `/metrics`, to whoever reaches the port: keep it off the public network (a pod port the
        // scraper reaches, not the load balancer's). Bound like the public port (`AMPUP_MEMORY_SERVE_BIND`).
        let listener = tokio::net::TcpListener::bind((bind.as_str(), port)).await?;
        eprintln!("metrics on {bind}:{port}/metrics");
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((conn, _)) = listener.accept().await else {
                    continue;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                        let state = state.clone();
                        async move {
                            Ok::<_, hyper::Error>(if req.uri().path() == "/metrics" {
                                metrics_reply(&state)
                            } else {
                                Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(Full::new(Bytes::new()))
                                    .unwrap()
                            })
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(conn), svc)
                        .await;
                });
            }
        });
    }
    if let Some(fn_port) = std::env::var("AMPUP_MEMORY_FN_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
    {
        let (state, bind) = (state.clone(), bind.clone());
        tokio::spawn(async move {
            if let Err(e) = listen(state, &bind, fn_port, Port::Internal, None).await {
                eprintln!("internal port {fn_port} stopped: {e:#}");
            }
        });
    }
    if let Some(keyed_port) = options.keyed_port {
        keyed_listener(&state, keyed_port).await?;
    }
    let stop = async {
        match options.shutdown {
            Some(n) => n.notified().await,
            None => shutdown_signal().await,
        }
    };
    // Boxed, not pinned in place: dropped once the drain is over, which stops taking connections.
    let mut serving = Box::pin(listen(state.clone(), &bind, port, Port::Public, public));
    tokio::select! {
        r = &mut serving => {
            // The port stopped: no one is served here, so the next server takes the writing over.
            let _ = tokio::time::timeout(Duration::from_secs(5), state.writer.release()).await;
            return r;
        }
        _ = stop => eprintln!("shutting down"),
    }
    // Out of rotation first (`/ready` answers 503), while still answering: until the load balancer has
    // seen it, callers are still sent here, and a closed port would refuse them. Meanwhile the background
    // work stops (no commit of it lands after this: the lease is stopped, so its fenced store refuses them),
    // what was already being committed lands, and the lease goes to the next server at once.
    state
        .stopping
        .store(true, std::sync::atomic::Ordering::Release);
    let drain = shutdown_drain();
    let handover = async {
        // Held before the work stops (dropping its stores): their group commits are what may be in flight.
        let writing: Vec<Arc<Store>> = state
            .writing
            .lock()
            .unwrap()
            .drain(..)
            .filter_map(|w| w.upgrade())
            .collect();
        for task in state.background.lock().unwrap().drain(..) {
            task.abort();
        }
        // Session rows still held (an end, a judge's verdict) are written while this server still holds the lease,
        // the background work that makes them stopped: once the lease is stopped its fenced store refuses a write,
        // and they would be lost with the process.
        match tokio::time::timeout(Duration::from_secs(15), crate::sessions::flush()).await {
            Ok(Ok(n)) => eprintln!("sessions: wrote {n} held rows"),
            Ok(Err(e)) => eprintln!("sessions: held rows not written before the handover: {e:#}"),
            Err(_) => eprintln!("sessions: held rows not written before the handover: over 15s"),
        }
        state.writer.stop();
        let settled = futures::future::join_all(writing.iter().map(|s| s.commits_settled()));
        if tokio::time::timeout(Duration::from_secs(10), settled)
            .await
            .is_err()
        {
            eprintln!("shutting down: a commit still in flight after 10s");
        }
        // The next server takes the background writing over now, not once the lease lapses.
        let _ = tokio::time::timeout(Duration::from_secs(5), state.writer.release()).await;
    };
    eprintln!(
        "shutting down: still answering for {}s (AMPUP_MEMORY_SHUTDOWN_DRAIN_SECS) while out of rotation",
        drain.as_secs()
    );
    tokio::select! {
        r = &mut serving => r?,
        _ = async { tokio::join!(handover, tokio::time::sleep(drain)) } => {}
    }
    // No new connections from here. The requests being answered are answered, up to
    // AMPUP_MEMORY_SHUTDOWN_WAIT_SECS: a search 30 s into a loaded cell ends with its answer, not with a cut
    // connection that the proxy in front (another cell, the ingress) turns into a 502 for its caller.
    drop(serving);
    state.closing.send_replace(true);
    let open = state.closing.receiver_count();
    if open > 0 {
        let wait = shutdown_wait();
        eprintln!(
            "shutting down: {open} connections finishing their requests (at most {}s, AMPUP_MEMORY_SHUTDOWN_WAIT_SECS)",
            wait.as_secs()
        );
        let started = Instant::now();
        // What is buffered so far is written meanwhile: a request that outlasts the pod's grace period doesn't
        // take it along. What the requests add is written after.
        let (finished, ()) = tokio::join!(
            tokio::time::timeout(wait, state.closing.closed()),
            flush_buffers(&state)
        );
        match finished {
            Ok(()) => eprintln!(
                "shutting down: requests answered in {} ms",
                started.elapsed().as_millis()
            ),
            Err(_) => eprintln!(
                "shutting down: {} connections still answering after {}s: cut",
                state.closing.receiver_count(),
                wait.as_secs()
            ),
        }
    }
    flush_buffers(&state).await;
    Ok(())
}

/// Writes the buffered audit events, the held session rows and the Studio readers not written down yet, each bounded:
/// a catalog that doesn't answer doesn't keep the process from stopping.
async fn flush_buffers(state: &State) {
    // A reader seen within the last write's interval is still read by the next server's warm-up.
    if tokio::time::timeout(Duration::from_secs(10), home_readers::write_due(state))
        .await
        .is_err()
    {
        eprintln!("home readers not written at shutdown: the catalog took over 10s");
    }
    let store = state.store.read().unwrap().clone();
    match tokio::time::timeout(Duration::from_secs(10), state.audit.flush(&store)).await {
        Ok(Ok(n)) => eprintln!("audit: wrote {n} buffered events"),
        Ok(Err(e)) => eprintln!("audit: buffered events lost at shutdown: {e:#}"),
        Err(_) => eprintln!("audit: buffered events lost at shutdown: the catalog took over 10s"),
    }
    match tokio::time::timeout(Duration::from_secs(20), crate::sessions::flush()).await {
        Ok(Ok(n)) => eprintln!("sessions: wrote {n} held rows"),
        Ok(Err(e)) => eprintln!("sessions: held rows lost at shutdown: {e:#}"),
        Err(_) => eprintln!("sessions: held rows lost at shutdown: the catalog took over 20s"),
    }
}

/// How long a stopping server, past its drain, waits for the requests it is answering:
/// `AMPUP_MEMORY_SHUTDOWN_WAIT_SECS`, default 60 (a search on a loaded cell, an advice call). The wait ends when
/// the last one is answered, so a server with none stops at once.
fn shutdown_wait() -> Duration {
    Duration::from_secs(
        std::env::var("AMPUP_MEMORY_SHUTDOWN_WAIT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60),
    )
}

/// How long a stopping server goes on answering while out of rotation (`/ready` 503):
/// `AMPUP_MEMORY_SHUTDOWN_DRAIN_SECS`, default 5 (endpoint removal reaches kube-proxy and ingresses in a
/// few seconds). A pod spec's `preStop` sleep gives the same, before SIGTERM.
fn shutdown_drain() -> Duration {
    Duration::from_secs(
        std::env::var("AMPUP_MEMORY_SHUTDOWN_DRAIN_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5),
    )
}

/// SIGTERM (how Cloud Run and Kubernetes stop a container) or Ctrl-C.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => return std::future::pending().await,
            };
        tokio::select! {
            _ = term.recv() => {}
            _ = ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    ctrl_c().await
}

async fn ctrl_c() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await
    }
}

/// How long a request (or an MCP tool call) takes before it is logged as slow: `AMPUP_MEMORY_SLOW_REQUEST_MS`.
fn slow_after() -> Duration {
    static SLOW: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
        Duration::from_millis(
            std::env::var("AMPUP_MEMORY_SLOW_REQUEST_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1000),
        )
    });
    *SLOW
}

async fn listen(
    state: Arc<State>,
    bind: &str,
    port: u16,
    kind: Port,
    bound: Option<std::net::TcpListener>,
) -> Result<()> {
    let (internal, keyed) = (kind == Port::Internal, kind == Port::Keyed);
    let listener = match bound {
        Some(l) => {
            l.set_nonblocking(true)?;
            tokio::net::TcpListener::from_std(l)?
        }
        None => tokio::net::TcpListener::bind((bind, port)).await?,
    };
    eprintln!(
        "serving {} on {bind}:{port}{}",
        state.scope.namespace(),
        match kind {
            Port::Internal => " (internal: app service functions)",
            Port::Keyed => " (keyed: the org's reader and writer keys only, never its admin)",
            Port::Public => "",
        }
    );
    let slow = slow_after();
    // How much this port takes on at once (`ratelimit::Caps`): connections, and requests being answered.
    let caps = state.limiter.caps();
    let open = caps
        .connections
        .map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
    let answering = caps
        .in_flight
        .map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
    loop {
        // A client that gave up before we accepted, or no file descriptors left for a moment: keep
        // serving everyone else.
        let conn = match listener.accept().await {
            Ok((conn, _)) => conn,
            Err(e) => {
                eprintln!("accept failed (still listening): {e}");
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        let held = match &open {
            None => None,
            Some(open) => match open.clone().try_acquire_owned() {
                Ok(p) => Some(p),
                Err(_) => {
                    tokio::spawn(too_many_connections(conn));
                    continue;
                }
            },
        };
        let state = state.clone();
        let answering = answering.clone();
        let mut closing = state.closing.subscribe();
        tokio::spawn(async move {
            let _held = held;
            let svc = hyper::service::service_fn(move |mut req: Request<Incoming>| {
                let state = state.clone();
                let answering = answering.clone();
                let answered = async move {
                    // The keyed port: a key of the served org, on a memory route, before anything else is read.
                    if keyed && let Some(refused) = keyed_gate(&state, &mut req).await {
                        return Ok(refused);
                    }
                    // Past the cap a request is answered at once, unread; the probes always are, so a busy
                    // server isn't restarted as a dead one.
                    let probe = matches!(req.uri().path(), "/ready" | "/health" | "/healthz");
                    let _answering = match answering.map(|a| a.try_acquire_owned()) {
                        Some(Err(_)) if !probe => return Ok(busy(StatusCode::SERVICE_UNAVAILABLE)),
                        a => a,
                    };
                    // Counted and timed by route template and status: never the caller's own path. The hooks'
                    // `/mcp/hook` apart from `/mcp`, and each console page's route apart from `other`.
                    let route = audit::metric_route(req.uri().path());
                    // A read someone is looking at the page for: background loops step aside while it runs.
                    let _interactive = INTERACTIVE_ROUTES
                        .contains(&req.uri().path())
                        .then(crate::priority::Interactive::begin);
                    let started = Instant::now();
                    let _running = crate::running::running(format!("request {route}"));
                    // Its lines name the org it selected, then the one its scope is in (`log_org`).
                    // An alias is taken as the org it names, from here on ([`named_org`]).
                    let selected = named_org(&state, &mut req).await;
                    crate::log_org::with(selected.clone().as_deref(), async move {
                        // A request for another cell's org, answered by that cell (or 503), never here.
                        let to = (!internal)
                            .then_some(selected)
                            .flatten()
                            .filter(|org| cell::elsewhere(org));
                        let req = match to {
                            Some(org) => Ok(match may_forward(&state, &req).await {
                                Some(refused) => refused,
                                None => {
                                    cell::forward(&org, req, MAX_RUNS_BODY.max(MAX_INGEST_BODY))
                                        .await
                                }
                            }),
                            None => Err(req),
                        };
                        // Boxed: the request's future is large, and held in the timer's it would be on the stack.
                        let (r, timed) = crate::phases::timed(Box::pin(crate::running::within(
                            &_running,
                            Box::pin(async {
                                match req {
                                    Ok(r) => Ok(r),
                                    // An approval link from a join-request mail (`join`): the page that asks,
                                    // and the POST that approves. The sealed token is the credential (an admin's
                                    // mail client has no bearer token). Dispatched here, not in `handle`, whose
                                    // frame is at the size a debug build's test thread can take.
                                    Err(req)
                                        if !internal
                                            && req.uri().path() == join::APPROVE_PATH
                                            && (!state.loopback_only
                                                || addressed_to_this_machine(req.headers())) =>
                                    {
                                        let query =
                                            req.uri().query().unwrap_or_default().to_string();
                                        Ok(join::route(state.clone(), req, query).await)
                                    }
                                    // The weekly digest's unsubscribe link (`unsubscribe`): its sealed token is the
                                    // credential, as an approval link's is.
                                    Err(req)
                                        if !internal
                                            && req.uri().path()
                                                == crate::digest::UNSUBSCRIBE_PATH
                                            && (!state.loopback_only
                                                || addressed_to_this_machine(req.headers())) =>
                                    {
                                        let query =
                                            req.uri().query().unwrap_or_default().to_string();
                                        Ok(unsubscribe::route(state.clone(), req, query).await)
                                    }
                                    // The Studio (`studio`), on `serve --local` only: the files of a web page, which
                                    // call the routes `handle` answers.
                                    Err(req)
                                        if !internal
                                            && state.loopback_only
                                            && studio::is_studio(req.uri().path())
                                            && addressed_to_this_machine(req.headers()) =>
                                    {
                                        Ok(studio::route(req.method(), req.uri().path()))
                                    }
                                    Err(req) => {
                                        // Its reads of a scope wait for one state of it at most
                                        // (`one_state_per_request`).
                                        let (r, limit) = crate::limits::watching(crate::loads::by(
                                            "request",
                                            crate::one_state_per_request(
                                                crate::lagging_past_endings(
                                                    false,
                                                    Box::pin(handle(state.clone(), req, internal)),
                                                ),
                                            ),
                                        ))
                                        .await;
                                        // A write or a model call an org's limits refused, which the handler
                                        // answered as a failure: answered as the refusal it is.
                                        match (r, limit) {
                                            (Ok(r), Some(l)) if r.status().is_server_error() => {
                                                Ok(Response::builder()
                                                    .status(limit_status(&l))
                                                    .header("content-type", "application/json")
                                                    .body(Full::new(Bytes::from(
                                                        l.body().to_string(),
                                                    )))
                                                    .unwrap())
                                            }
                                            (r, _) => r,
                                        }
                                    }
                                }
                            }),
                        )))
                        .await;
                        let took = started.elapsed();
                        state
                            .metrics
                            .request_seconds
                            .with_label_values(&[route])
                            .observe(took.as_secs_f64());
                        // A Studio read, by its op and org: timed where it was answered, never on a front that
                        // forwarded it (which names none).
                        if let Some(read) = &timed.studio_read {
                            state
                                .metrics
                                .studio_read_seconds
                                .with_label_values(&[read.op, &read.org])
                                .observe(took.as_secs_f64());
                        }
                        if let Ok(r) = &r {
                            state
                                .metrics
                                .requests
                                .with_label_values(&[route, r.status().as_str()])
                                .inc();
                            if took >= slow {
                                // A Studio read says which: a `/browse` is any of them.
                                let op = timed
                                    .studio_read
                                    .as_ref()
                                    .map_or(String::new(), |r| format!(" {}", r.op));
                                eprintln!(
                                    "slow request: {route}{op} {} in {} ms (ms since start: {})",
                                    r.status().as_u16(),
                                    took.as_millis(),
                                    timed.marks
                                );
                            }
                        }
                        r
                    })
                    .await
                };
                // A streamed agent run's reply (`agent_run::Streamed`): its events are the body, as they come.
                async move {
                    answered.await.map(|r| {
                        let lines = r
                            .extensions()
                            .get::<agent_run::Streamed>()
                            .and_then(agent_run::Streamed::take);
                        match lines {
                            Some(lines) => r.map(|_| http_body_util::Either::Right(lines)),
                            None => r.map(http_body_util::Either::Left),
                        }
                    })
                }
            });
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(caps.header_timeout)
                .serve_connection(TokioIo::new(conn), svc);
            tokio::pin!(conn);
            tokio::select! {
                _ = conn.as_mut() => {}
                // Stopping: the request under way is answered, then the connection closes (no next one on it).
                _ = async { drop(closing.wait_for(|c| *c).await) } => {
                    conn.as_mut().graceful_shutdown();
                    let _ = conn.await;
                }
            }
        });
    }
}

/// A connection past `AMPUP_MEMORY_MAX_CONNECTIONS`: answered 503 and closed, without reading it.
async fn too_many_connections(mut conn: tokio::net::TcpStream) {
    use tokio::io::AsyncWriteExt;
    let answer = b"HTTP/1.1 503 Service Unavailable\r\nretry-after: 1\r\ncontent-type: application/json\r\n\
        content-length: 40\r\nconnection: close\r\n\r\n{\"error\": \"too many connections, retry\"}";
    let _ = tokio::time::timeout(Duration::from_secs(1), conn.write_all(answer)).await;
    let _ = conn.shutdown().await;
}

/// The answer past a cap on requests at once (`ratelimit::Caps`): 503 for this server's, 429 for a caller's.
fn busy(status: StatusCode) -> Response<Full<Bytes>> {
    let body = match status {
        StatusCode::TOO_MANY_REQUESTS => {
            json!({"error": "too many of your requests under way at once", "retry_after_secs": 1})
        }
        _ => json!({"error": "this server is busy, retry", "retry_after_secs": 1}),
    };
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header(hyper::header::RETRY_AFTER, "1")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

/// A route's answer when the catalog or the object store throttled it (BigLake's 429): 503, asked again after the
/// wait the upstream named ([`memstore_core::wait_hint`]). Not a failure of the server's: reported as a warning
/// ([`crate::report::failure`]).
fn throttled_reply(e: &anyhow::Error) -> Response<Full<Bytes>> {
    let wait = memstore_core::wait_hint(e).as_secs().max(1);
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header("content-type", "application/json")
        .header(hyper::header::RETRY_AFTER, wait)
        .body(Full::new(Bytes::from(
            json!({"error": "the catalog is busy: try again shortly", "retry_after_secs": wait})
                .to_string(),
        )))
        .unwrap()
}

/// Who made a request on the public port.
struct Authed {
    who: Principal,
    /// How they signed in (a person, through which org's provider).
    via: SignIn,
    /// Holds an admin API key.
    admin: bool,
}

/// A token shown to be BigQuery's service agent, whose caller is the body's `sessionUser`: the one sign-in the
/// headers alone don't finish ([`handle`] reads the body for it once the token is shown to be the agent's).
#[derive(Debug)]
struct NeedsSessionUser;

impl std::fmt::Display for NeedsSessionUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BigQuery call without sessionUser")
    }
}

impl std::error::Error for NeedsSessionUser {}

/// A refusal for the audit: the org it is recorded under, the caller, the status and why ([`handle`]'s).
type Refuse<'a> = dyn Fn(Option<(String, i64)>, &str, u16, audit::Reason) + Sync + 'a;

/// One more request under way for `a` (`AMPUP_MEMORY_MAX_IN_FLIGHT_PER_CALLER`), counted by the same id as its rate
/// limit; when it already has the most a caller may, the 429 that answers it, recorded as a rate limit is.
async fn begin(
    state: &State,
    a: &Authed,
    org: Option<&str>,
    refused: &Refuse<'_>,
) -> Result<Option<ratelimit::UnderWay>, Box<Response<Full<Bytes>>>> {
    let Some((class, id)) = limit_key(state, &a.who, &a.via, a.admin) else {
        return Ok(None);
    };
    if let Some(u) = state.limiter.begin(&id) {
        return Ok(Some(u));
    }
    let org = member_org(state, Some(&a.who), &a.via, org).await;
    refused(org, a.who.user(), 429, audit::Reason::RateLimited);
    state
        .metrics
        .rate_limited
        .with_label_values(&[class.as_str()])
        .inc();
    Err(Box::new(busy(StatusCode::TOO_MANY_REQUESTS)))
}

/// What a request costs in rate-limit tokens: one for each row, episode, run, reward or fact a batch route
/// carries (at least one), so a batch costs what its requests one at a time would.
fn request_cost(path: &str, body: &[u8]) -> usize {
    use serde::de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor};
    /// How many items a value holds if it is a list (anything else: none), counted without keeping them.
    struct Len(usize);
    impl<'de> serde::Deserialize<'de> for Len {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Len;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("any value")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Len, A::Error> {
                    let mut n = 0;
                    while a.next_element::<IgnoredAny>()?.is_some() {
                        n += 1;
                    }
                    Ok(Len(n))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Len, A::Error> {
                    while a.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(Len(0))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Len, E> {
                    Ok(Len(0))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Len, E> {
                    Ok(Len(0))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Len, E> {
                    Ok(Len(0))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Len, E> {
                    Ok(Len(0))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Len, E> {
                    Ok(Len(0))
                }
                fn visit_unit<E: de::Error>(self) -> Result<Len, E> {
                    Ok(Len(0))
                }
            }
            d.deserialize_any(V)
        }
    }
    let fields: &[&str] = match path {
        "/search" | "/episode" | "/document" | "/query" => &["data", "calls"],
        "/ingest" => &["episodes"],
        "/runs" => &["runs"],
        "/runs/reward" => &["rewards"],
        "/facts" => &["facts"],
        _ => return 1,
    };
    // Each top-level field's length, the last of a repeated one as the route reads it.
    let top: HashMap<String, Len> = serde_json::from_slice(body).unwrap_or_default();
    fields
        .iter()
        .filter_map(|f| top.get(*f).map(|l| l.0))
        .max()
        .unwrap_or(0)
        .max(1)
}

/// Who refusals of a caller an org's own identity provider signed in are counted under once that provider has
/// many refused ([`audit::Recorder::refusal_via`]): it can mint any name, so its names alone can't fill the audit.
fn refusal_voucher(via: &SignIn) -> Option<String> {
    let orgs =
        |o: &std::collections::BTreeSet<String>| o.iter().cloned().collect::<Vec<_>>().join(",");
    match (&via.orgs, &via.auth0_org) {
        (_, Some(o)) if via.auth0 => Some(format!("auth0:{o}")),
        (Some(o), _) if via.person => Some(format!("idp:{}", orgs(o))),
        _ => None,
    }
}

/// Whether a request for another cell's org may be sent there: one with a body only once its caller has signed
/// in here (the cells share the directory), so no one's body is read before they are known.
async fn may_forward(state: &State, req: &Request<Incoming>) -> Option<Response<Full<Bytes>>> {
    let h = req.headers();
    let body = h.contains_key(hyper::header::TRANSFER_ENCODING)
        || h.get(hyper::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            .is_some_and(|n| n > 0);
    if !body {
        return None;
    }
    let (source, token, via_iap) = state.pick(h);
    let why = match source {
        None => audit::Reason::NoCredential,
        Some(src) => match request_principal(state, src, token.as_deref(), via_iap, None).await {
            Ok(_) => return None,
            Err(e) if e.is::<NeedsSessionUser>() => return None,
            Err(e) if upstream_failure(&e) => {
                let mut r = json_reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": "sign-in is unavailable for a moment, try again"}),
                );
                r.headers_mut()
                    .insert(hyper::header::RETRY_AFTER, "5".parse().unwrap());
                return Some(r);
            }
            Err(e) => audit::Reason::of_401(&e.to_string()),
        },
    };
    let route = audit::route(req.uri().path());
    state
        .metrics
        .refusals
        .with_label_values(&[why.code()])
        .inc();
    state.audit.refusal(None, "-", route, 401, why);
    Some(json_reply(
        StatusCode::UNAUTHORIZED,
        json!({"error": "unauthorized"}),
    ))
}

/// The principal for a request on the public port.
/// Whether a sign-in failed on an upstream rather than on the credential: a timeout or a refused
/// connection, or a 429 or 5xx from the tenant (userinfo, its keys), the object store or the catalog
/// (the directory). A 4xx about the token itself (userinfo's 401) is the credential's.
fn upstream_failure(e: &anyhow::Error) -> bool {
    let transient = |s: u16| s == 429 || (500..600).contains(&s);
    e.chain().any(|c| {
        if let Some(r) = c.downcast_ref::<reqwest::Error>() {
            return r.is_timeout()
                || r.is_connect()
                || r.status().is_some_and(|s| transient(s.as_u16()));
        }
        if let Some(o) = c.downcast_ref::<opendal::Error>() {
            return o.is_temporary();
        }
        // The REST catalog keeps the status only as text: `status: 429 Too Many Requests`.
        if let Some(i) = c.downcast_ref::<iceberg::Error>() {
            let text = i.to_string();
            return i.retryable()
                || text.split("status: ").skip(1).any(|t| {
                    t.get(..3)
                        .and_then(|s| s.parse().ok())
                        .is_some_and(transient)
                });
        }
        false
    })
}

async fn request_principal(
    state: &State,
    source: &Identity,
    caller_token: Option<&str>,
    via_iap: bool,
    session_user: Option<&str>,
) -> Result<Authed> {
    let groups: Vec<&str> = state.groups.iter().map(String::as_str).collect();
    let plain = |who| Authed {
        who,
        via: SignIn::default(),
        admin: false,
    };
    if matches!(source, Identity::Fixed) {
        // `serve --local`: its one caller owns the data directory it serves, so they are the admin of the org it
        // serves (`SignIn::local_admin`). Not on any other server that identifies no one (the dev loop's), whose
        // callers are anyone who reaches it.
        let local_admin = match &state.scope {
            Scope::Org | Scope::NamedOrg(_) if state.loopback_only => {
                state.scope.org_name().map(String::from)
            }
            _ => None,
        };
        return Ok(Authed {
            who: Principal::new(SERVICE_PRINCIPAL, &groups),
            via: SignIn {
                local_admin,
                ..Default::default()
            },
            admin: false,
        });
    }
    // Fail closed: no token, or a lookup that fails, is no access.
    let token = caller_token.ok_or_else(|| anyhow::anyhow!("no caller token"))?;
    // Who is disabled, and every closure edit, as the directory says now (changed through any server).
    sync_closures(state).await?;
    // A pushed closure change bumps the generation, so cached callers are re-made on their next request.
    let cache_key = |id: &str| -> String {
        sha2::Sha256::digest(format!(
            "{id}\0{}\0{}",
            session_user.unwrap_or(""),
            state.closures.generation()
        ))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
    };
    let from_cache = |key: &str| {
        state
            .callers
            .lock()
            .unwrap()
            .get(key)
            .filter(|(at, _)| at.elapsed() < CALLER_TTL)
            .map(|(_, p)| p.clone())
    };
    // Token identity and IAP's assertion are checked on every request (a signature check is cheap), so
    // neither outlives its `exp` or its signing key, and a pushed closure change lands at once. What a
    // platform answers about a caller (their Snowflake roles, their Google groups) is cached.
    let cached = !matches!(source, Identity::Token(_));
    let mut key = cache_key(token);
    if cached
        && !via_iap
        && let Some(p) = from_cache(&key)
    {
        return Ok(plain(p));
    }
    let p = match source {
        Identity::Google { iap: Some(iap), .. } if via_iap => {
            let email = iap.verify(token).await?;
            // Cached by person, not by assertion: the same groups whichever assertion IAP minted.
            key = cache_key(&format!("iap\0{email}"));
            if let Some(p) = from_cache(&key) {
                return Ok(plain(p));
            }
            let groups = match platform::google_groups(&email).await {
                Ok(groups) => groups,
                Err(e) => {
                    eprintln!("groups of {email} unavailable (no group access): {e:#}");
                    vec![]
                }
            };
            gateway_principal(state, email, groups)?
        }
        Identity::Google { bigquery, .. } => {
            let (email, sub) = platform::google_caller(
                token,
                state
                    .cloud_run_verifies
                    .load(std::sync::atomic::Ordering::Relaxed),
                &state.audiences(),
            )
            .await?;
            // Only BigQuery's own service agent (known by its subject id: its tokens carry no email) may say
            // which user it calls for; anyone else is their verified email.
            let bigquery = bigquery
                .clone()
                .or_else(|| state.learned_bigquery.read().unwrap().clone());
            let user = if bigquery.as_deref() == Some(sub.as_str()) {
                session_user
                    .filter(|u| !u.is_empty())
                    .ok_or_else(|| anyhow::Error::new(NeedsSessionUser))?
                    .to_string()
            } else {
                email.ok_or_else(|| anyhow::anyhow!("token has no verified email"))?
            };
            let groups = match platform::google_groups(&user).await {
                Ok(groups) => groups,
                Err(e) => {
                    eprintln!("groups of {user} unavailable (no group access): {e:#}");
                    vec![]
                }
            };
            gateway_principal(state, user, groups)?
        }
        Identity::Token(auth) => {
            // Orgs' own providers and keys live in the directory: read it only for a token that may be
            // theirs. A key the deployment's own keys don't know may be an org's.
            // A bearer that is one of the directory's keys is that key, on every server, whatever a keys file
            // says; an admin file key is the keys file's alone. A non-admin file key the directory doesn't
            // have reads this server's own scope, never an org's (it is bound to none), and a server that
            // reads every request through the directory takes none (`file_keys` names each in an ALERT).
            let file_key = match token.starts_with(auth::KEY_PREFIX) {
                true => Some(auth.key_caller(token)),
                false => None,
            };
            let mut bound_to_none = false;
            // A provisioner key is named by its keys-file row: the orgs it creates are its own.
            let provisioner_id = file_key
                .as_ref()
                .and_then(|f| f.as_ref())
                .filter(|k| k.provisioner)
                .map(|k| k.id.clone());
            // A provisioner or platform key is the keys file's alone too, as an admin key is, and binds to no org.
            // Signed in by the directory as this server holds it (`directory_auth`), and, when that refuses
            // the bearer and is more than the max staleness old, again by the directory read now: a key, a
            // provider or an org made through another server just now is taken here as soon as before.
            let mut strict = false;
            let c = loop {
                let store = state.store.read().unwrap().clone();
                let lagging = !strict
                    && store
                        .directory_age()
                        .is_none_or(|a| a >= store.max_staleness());
                let signed: Result<auth::Caller> = async {
                    Ok(
                        if let Some(file_key) = &file_key
                            && file_key
                                .as_ref()
                                .is_none_or(|k| !k.admin && !k.provisioner && k.platform.is_none())
                        {
                            let d = directory_auth(state, strict).await?;
                            match file_key {
                                Some(f) if !d.keys.iter().any(|k| k.sha256 == f.sha256) => {
                                    anyhow::ensure!(
                                        !state.directory_only,
                                        "api key {} is a keys-file key, which this server doesn't take (it reads every request through the directory): an org's memory takes one of the org's keys",
                                        f.id
                                    );
                                    bound_to_none = true;
                                    auth.authenticate(token).await?
                                }
                                _ => auth::org_key_caller(token, &d.keys)?,
                            }
                        } else {
                            let d = if auth.wants_org_providers(token) {
                                directory_auth(state, strict).await?
                            } else {
                                DirectoryAuth::default()
                            };
                            auth.authenticate_any(token, &d.providers, &d.auth0_orgs)
                                .await?
                        },
                    )
                }
                .await;
                match signed {
                    Err(_) if lagging => {
                        strict = true;
                        bound_to_none = false;
                    }
                    signed => break signed?,
                }
            };
            anyhow::ensure!(!state.closures.any_disabled(&c.aliases), "user is disabled");
            if let Some(k) = &c.key {
                state.key_used(k);
            }
            let provisioner = match c.provisioner {
                true => Some(provisioner_id.unwrap_or_else(|| c.user.clone())),
                false => None,
            };
            let via = SignIn {
                person: c.person,
                orgs: match bound_to_none || c.provisioner || c.platform.is_some() {
                    true => Some(Default::default()),
                    false => c.orgs,
                },
                provisioner,
                groups: c.idp_groups,
                verified_email: c.email_verified,
                key: c.key,
                auth0: c.auth0,
                auth0_org: c.auth0_org,
                mfa: c.mfa,
                operator: c.operator,
                super_admin: c.super_admin,
                unverified: c.unverified,
                recorded: false,
                // A token proves a caller of a server with sign-in, never a local server's own caller.
                local_admin: None,
                platform: c.platform.clone(),
                tenant: None,
                // Set once the scope is known.
                read_only: false,
                // A held key is taken on a local server's keyed port only ([`keyed_gate`]).
                held: None,
            };
            // A platform key is its platform, holding none of its row's groups: in a tenant it reads as the tenant or
            // its member does (`tenants::enter`), never as anything the keys file says.
            if let Some(p) = &c.platform {
                return Ok(Authed {
                    who: Principal::from_parts(crate::people::tenants::service_user(p), vec![]),
                    via,
                    admin: false,
                });
            }
            let who = if c.person || via.key.is_some() {
                // Anyone an identity provider knows can sign in, and an org's key reads its own scope:
                // they hold nothing until the directory says so, not even the deployment's groups.
                // Closures (`/closure`, the team csv) name people by their email alone, so they hold only
                // for a sign-in whose email the deployment trusts: its own provider, the Auth0 tenant's own
                // connections, a key. An org's own provider (or an Auth0 Organization's enterprise
                // connection) says what the email is, and could name anyone's to get their groups.
                let org_says_who =
                    via.key.is_none() && via.orgs.is_some() && !(via.auth0 && via.verified_email);
                let groups = match org_says_who {
                    true => vec![],
                    false => state.closures.apply(&c.user, vec![]),
                };
                Principal::from_parts(c.user.clone(), groups)
            } else {
                token_principal(state, c.user, c.groups)
            };
            return Ok(Authed {
                who,
                via,
                admin: c.admin,
            });
        }
        _ => {
            let store = state.store.read().unwrap().clone();
            let candidates = store.acl_roles(&state.scope).await?;
            let (user, held) = platform::snowflake_caller(token, &candidates).await?;
            let roles = held.iter().map(|r| format!("role:{r}")).collect();
            gateway_principal(state, user, roles)?
        }
    };
    if cached {
        let mut cache = state.callers.lock().unwrap();
        cache.retain(|_, (at, _)| at.elapsed() < CALLER_TTL);
        cache.insert(key, (std::time::Instant::now(), p.clone()));
    }
    Ok(plain(p))
}

/// Reads the keys file again whenever it changes, for as long as the server runs: its keys take effect at once,
/// whole, so a key taken out of the file is refused here within a poll. One that can't be read or doesn't
/// parse keeps the keys last read, and says so (the log, `memstore_keys_file_failing`).
async fn keys_file_watch(state: Arc<State>) {
    let Some((path, every)) = state
        .token_auth()
        .and_then(|a| a.keys_file())
        .map(|(p, e)| (p.display().to_string(), e))
    else {
        return;
    };
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut passes = file_keys::Passes::default();
    loop {
        tick.tick().await;
        let Some(auth) = state.token_auth() else {
            return;
        };
        match auth.reload_keys_file() {
            Ok(Some((keys, admins))) => {
                eprintln!("keys file {path} changed: {keys} keys now ({admins} admin)")
            }
            Ok(None) => {}
            Err(e) => eprintln!("ALERT keys file {path}: {e:#}"),
        }
        // Its non-admin keys against the directory as it is now: said when that changes, imported where they can be.
        file_keys::pass(&state, &mut passes).await;
    }
}

/// The identity providers orgs connected (`memstore auth setup`) and their service keys (`memstore
/// apikey create`), from the directory requests are signed in by ([`Store::directory_behind`]): within its lag of
/// what any server changed, and at once of what this one did. Worked out again only when that fold is a new one.
///
/// `strict`: from the directory at most the max staleness old ([`Store::directory`]), for a bearer the lagging one
/// refused.
async fn directory_auth(state: &State, strict: bool) -> Result<DirectoryAuth> {
    let store = state.store.read().unwrap().clone();
    let read = match strict {
        true => store.directory().await,
        false => store.directory_behind().await,
    };
    let folded = match read {
        Ok(f) => f,
        // The catalog is throttling or down (as when every server restarts at once): the providers and keys read
        // last stand for up to the hard staleness limit, so callers already known here aren't refused or told to
        // retry for it. What changed in the directory since takes effect once it is read again.
        Err(e) if upstream_failure(&e) => match &*state.providers.lock().unwrap() {
            Some((at, _, d)) if at.elapsed() < store.hard_staleness() => {
                static SAID: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
                let mut said = SAID.lock().unwrap();
                if said.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
                    *said = Some(Instant::now());
                    eprintln!(
                        "sign-in: the directory can't be read now, using the providers and keys read {} ms ago: {e:#}",
                        at.elapsed().as_millis()
                    );
                }
                return Ok(d.clone());
            }
            _ => return Err(e),
        },
        Err(e) => return Err(e),
    };
    if let Some((_, f, d)) = &*state.providers.lock().unwrap()
        && Arc::ptr_eq(f, &folded)
    {
        return Ok(d.clone());
    }
    let dir = &folded.dir;
    let keys = dir
        .orgs
        .iter()
        .flat_map(|(org, o)| {
            o.keys.iter().map(|(name, k)| auth::OrgKey {
                org: org.clone(),
                name: name.clone(),
                team: k.team.clone(),
                role: k.role,
                expires_at: k.expires_at,
                sources: k.sources.clone(),
                owner: k.owner.clone(),
                held: k.held,
                sha256: k.sha256.clone(),
            })
        })
        .collect();
    let providers: Vec<auth::OrgProvider> = dir
        .orgs
        .iter()
        .filter_map(|(org, o)| {
            o.provider.as_ref().map(|p| auth::OrgProvider {
                org: org.clone(),
                issuer: p.issuer.clone(),
                client_ids: p.client_ids.clone(),
                groups_claim: p.groups_claim.clone(),
            })
        })
        .collect();
    let auth0_orgs = dir
        .orgs
        .iter()
        .filter_map(|(org, o)| Some((org.clone(), o.auth0_org.clone()?)))
        .collect();
    let d = DirectoryAuth {
        providers,
        keys,
        auth0_orgs,
    };
    *state.providers.lock().unwrap() = Some((std::time::Instant::now(), folded.clone(), d.clone()));
    Ok(d)
}

/// `/acl_roles` (internal port; rows `[row, secret]`): the roles named in committed ACLs, for the app's wrapper
/// to check against the caller's session.
async fn acl_role_rows(state: &State, body: &[u8]) -> Result<Value> {
    let req: Value = serde_json::from_slice(body)?;
    let rows = req["data"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("expected data rows"))?;
    anyhow::ensure!(rows.len() <= MAX_ROWS, "too many rows");
    let store = state.store.read().unwrap().clone();
    let roles = store.acl_roles(&state.scope).await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let given = r[1].as_str().unwrap_or_default();
        let ok = state.fn_secret.as_deref().is_some_and(|s| {
            s.len() == given.len() && s.bytes().zip(given.bytes()).all(|(a, b)| a == b)
        });
        anyhow::ensure!(ok, "internal call without the app's secret");
        out.push(json!([r[0], roles]));
    }
    Ok(json!({ "data": out }))
}

/// The principal an internal-port row names: its last three values are (secret, user, roles).
fn row_principal(state: &State, row: &[Value]) -> Result<Principal> {
    let n = row.len();
    anyhow::ensure!(n >= 4, "row carries no caller identity");
    let secret = row[n - 3].as_str().unwrap_or_default();
    let ok = state.fn_secret.as_deref().is_some_and(|s| {
        s.len() == secret.len() && s.bytes().zip(secret.bytes()).all(|(a, b)| a == b)
    });
    anyhow::ensure!(ok, "internal call without the app's secret");
    let user = row[n - 2].as_str().unwrap_or_default();
    anyhow::ensure!(!user.is_empty(), "row carries no caller");
    let roles: Vec<String> = row[n - 1]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|r| r.as_str())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let roles = roles.iter().map(|r| format!("role:{r}")).collect();
    gateway_principal(state, user.to_string(), roles)
}

/// The caller a platform's gateway proves (Snowflake, Cloud Run), with what the platform says they hold:
/// the same closure edits, team csv and disabling as a token caller. A disable bumps the closure generation,
/// so a cached gateway caller is re-made and refused on their next request.
fn gateway_principal(state: &State, user: String, held: Vec<String>) -> Result<Principal> {
    anyhow::ensure!(
        !state.closures.any_disabled(std::slice::from_ref(&user)),
        "user is disabled"
    );
    Ok(token_principal(state, user, held))
}

/// `who` reading org `org`'s memory as one of its members does: with what is shared with the whole org
/// (`auth::acl::org_wide`), as a read the directory resolved adds it. For `/admin` ops that read facts as the
/// admin, who names the org in the request rather than selecting it.
fn as_member(who: &Principal, org: &str) -> Principal {
    let mut w = who.clone();
    let all = auth::acl::org_wide(org);
    if !w.groups().contains(&all) {
        w.add_groups([all]);
    }
    w
}

/// The caller a token proves, with the deployment's groups and any membership changes pushed since.
fn token_principal(state: &State, user: String, token_groups: Vec<String>) -> Principal {
    let mut groups = state.groups.clone();
    groups.extend(token_groups);
    let groups = state.closures.apply(&user, groups);
    Principal::from_parts(user, groups)
}

/// `AMPUP_MEMORY_CALLER_IDENTITY=token`'s configuration, from the environment.
async fn token_auth_from_env() -> Result<auth::TokenAuth> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let need = |k: &str| var(k).ok_or_else(|| anyhow::anyhow!("{k} is not set"));
    let keys = match (
        var("AMPUP_MEMORY_JWT_SECRET"),
        var("AMPUP_MEMORY_JWT_PUBLIC_KEY"),
        var("AMPUP_MEMORY_JWT_JWKS_URL"),
    ) {
        (None, None, None) => None,
        (Some(s), None, None) => Some(auth::KeySource::Secret(s)),
        (None, Some(p), None) => Some(auth::KeySource::Pem(p)),
        (None, None, Some(u)) => Some(auth::KeySource::Jwks(u)),
        _ => anyhow::bail!(
            "set one of AMPUP_MEMORY_JWT_SECRET, AMPUP_MEMORY_JWT_PUBLIC_KEY, AMPUP_MEMORY_JWT_JWKS_URL"
        ),
    };
    let jwt = match keys {
        None => None,
        Some(keys) => {
            let mut opts = auth::JwtOptions::new(
                &need("AMPUP_MEMORY_JWT_ISSUER")?,
                &need("AMPUP_MEMORY_JWT_AUDIENCE")?,
            );
            // Bound to one org by a claim, unless the issuer has none (`AMPUP_MEMORY_JWT_ORG_CLAIM=none`).
            let claim = var("AMPUP_MEMORY_JWT_ORG_CLAIM").unwrap_or_else(|| "org".into());
            if claim != "none" {
                opts = opts.with_org(&claim, &need("AMPUP_MEMORY_ORG")?);
            }
            if let Some(c) = var("AMPUP_MEMORY_JWT_GROUPS_CLAIM") {
                opts.groups_claim = c;
            }
            if let Some(c) = var("AMPUP_MEMORY_JWT_USER_CLAIMS") {
                opts.user_claims = c.split(',').map(|c| c.trim().to_string()).collect();
            }
            opts.require_verified_email =
                var("AMPUP_MEMORY_JWT_REQUIRE_VERIFIED_EMAIL").as_deref() != Some("false");
            Some(auth::JwtConfig::new(keys, opts)?)
        }
    };
    // Read again whenever it changes (`keys_file_watch`): a key taken out of it stops working with no restart.
    let mut auth = match var("AMPUP_MEMORY_API_KEYS") {
        Some(path) => auth::TokenAuth::from_keys_file(std::path::Path::new(&path), jwt)?,
        None => auth::TokenAuth::new(None, jwt)?,
    };
    if var("AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS").is_some_and(|v| v == "1") {
        auth = auth.allow_local_issuers();
    }
    if let Some(issuer) = var("AMPUP_MEMORY_OIDC_ISSUER") {
        let audiences = crate::split_list(&var("AMPUP_MEMORY_OIDC_AUDIENCE").unwrap_or_default());
        auth = auth.with_oidc(auth::OidcConfig::discover(&issuer, audiences).await?);
    }
    // The platform's Auth0 tenant: unset, its tokens are nobody's. Its other settings without it are a
    // mistake, not a no-op.
    let client_ids = crate::split_list(&var("AMPUP_MEMORY_AUTH0_CLIENT_IDS").unwrap_or_default());
    let operators = var("AMPUP_MEMORY_AUTH0_OPERATORS_ORG");
    match var("AMPUP_MEMORY_AUTH0_ISSUER") {
        Some(issuer) => {
            let local = var("AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS").is_some_and(|v| v == "1");
            // This deployment as the resource MCP clients ask the tenant for (what the protected-resource
            // metadata names): an access token for it signs in like an ID token for the CLI's client.
            // TODO: confirm with the tenant's owner that resource-audience tokens from dynamically
            // registered clients are wanted on every deployment, not just a staging one.
            let resources = var("AMPUP_MEMORY_PUBLIC_URL")
                .map(|u| vec![format!("{}/mcp", u.trim_end_matches('/'))])
                .unwrap_or_default();
            let auth0 =
                auth::Auth0::discover(&issuer, client_ids, resources, operators, local).await?;
            auth = auth.with_auth0(auth0)?;
        }
        None => anyhow::ensure!(
            client_ids.is_empty() && operators.is_none(),
            "AMPUP_MEMORY_AUTH0_CLIENT_IDS and AMPUP_MEMORY_AUTH0_OPERATORS_ORG need AMPUP_MEMORY_AUTH0_ISSUER"
        ),
    }
    anyhow::ensure!(
        auth.has_credentials(),
        "token auth needs AMPUP_MEMORY_API_KEYS, a JWT key, AMPUP_MEMORY_OIDC_ISSUER or AMPUP_MEMORY_AUTH0_ISSUER"
    );
    Ok(auth)
}

/// One line of `memstore identity check`.
pub struct Check {
    pub what: String,
    pub ok: bool,
    /// Works, but should change (it doesn't fail the check).
    pub warn: bool,
    pub detail: String,
}

/// What `serve` would make of this environment's caller identity, each part tried the way `serve` tries it
/// (files read, JWKS fetched, the provider discovered, Cloud Run asked), so a wrong setting shows before a
/// user is refused.
const IAP_WITHOUT_GOOGLE: &str = "AMPUP_MEMORY_IAP_AUDIENCE is set but AMPUP_MEMORY_CALLER_IDENTITY has no `google`: the proxy's header would be ignored";

fn iap_set() -> bool {
    std::env::var("AMPUP_MEMORY_IAP_AUDIENCE").is_ok_and(|a| !a.is_empty())
}

pub async fn identity_check() -> Vec<Check> {
    let mut out = Vec::new();
    // Non-admin keys in a keys file: each is judged against the directory below.
    let mut file_keys: Option<String> = None;
    let mut file_rows: Vec<auth::KeyCaller> = vec![];
    let mut check = |what: &str, r: Result<String>| {
        out.push(Check {
            what: what.to_string(),
            ok: r.is_ok(),
            warn: false,
            detail: r.unwrap_or_else(|e| format!("{e:#}")),
        });
    };
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let spec = std::env::var("AMPUP_MEMORY_CALLER_IDENTITY").ok();
    let names: Vec<Option<&str>> = match spec.as_deref() {
        None => vec![None],
        Some(s) => s.split(',').map(str::trim).map(Some).collect(),
    };
    if names.len() > 1 {
        check(
            "order",
            Ok(format!(
                "{}: the first source whose credential a request carries decides",
                names
                    .iter()
                    .flatten()
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", then ")
            )),
        );
    }
    if iap_set() && !names.contains(&Some("google")) {
        check(
            "AMPUP_MEMORY_IAP_AUDIENCE",
            Err(anyhow::anyhow!(IAP_WITHOUT_GOOGLE)),
        );
    }
    for mode in names {
        match mode {
        None => check(
            "identity",
            Ok("fixed: AMPUP_MEMORY_CALLER_IDENTITY is unset, so every caller is one principal with the \
                groups given to `serve` (fine on a laptop, not for a shared server)"
                .into()),
        ),
        Some("snowflake") => {
            check(
                "identity",
                Ok("snowflake: the caller is the Snowflake user SPCS proves".into()),
            );
            check(
                "AMPUP_MEMORY_FN_SECRET",
                match var("AMPUP_MEMORY_FN_SECRET") {
                    Some(s) if s.len() >= 16 => {
                        Ok("set: the app's wrappers may name callers on the internal port".into())
                    }
                    Some(_) => Err(anyhow::anyhow!(
                        "shorter than 16 chars: the internal port will refuse every row"
                    )),
                    None => Ok("unset: no internal-port callers".into()),
                },
            );
        }
        Some("google") => {
            check(
                "identity",
                Ok("google: the caller is the Google identity in the ID token".into()),
            );
            check(
                "AMPUP_MEMORY_ID_AUDIENCE",
                match var("AMPUP_MEMORY_ID_AUDIENCE") {
                    None => Ok("unset: only tokens minted for this service's own URL".into()),
                    Some(a) => Ok(a),
                },
            );
            match auth::Iap::from_env() {
                Ok(None) => {}
                Ok(Some(iap)) => check("AMPUP_MEMORY_IAP_AUDIENCE", iap.probe().await),
                Err(e) => check("AMPUP_MEMORY_IAP_AUDIENCE", Err(e)),
            }
            check(
                "Cloud Run IAM",
                platform::cloud_run_verifies_callers()
                    .await
                    .and_then(|(ok, urls)| {
                        anyhow::ensure!(
                            ok,
                            "Cloud Run does not verify callers: signature-stripped tokens are refused"
                        );
                        Ok(format!("verifies callers of {}", urls.join(", ")))
                    }),
            );
        }
        Some("token") => {
            check(
                "identity",
                Ok("token: an API key (msk_…), a signed JWT, or a provider's ID token".into()),
            );
            match token_auth_from_env().await {
                Err(e) => check("token auth", Err(e)),
                Ok(auth) => {
                    let (keys, admins) = auth.key_counts();
                    if let Some(p) = var("AMPUP_MEMORY_API_KEYS").filter(|_| keys > admins) {
                        file_keys = Some(format!(
                            "{p} holds {} non-admin keys: they read this server's own scope only, and a server reading every request through the directory (AMPUP_MEMORY_DIRECTORY=required) takes none; an org's keys are directory keys (`ampup-memory apikey import --org <org> --from {p}` moves them)",
                            keys - admins
                        ));
                        file_rows = auth.file_key_callers();
                    }
                    check(
                        "AMPUP_MEMORY_API_KEYS",
                        match var("AMPUP_MEMORY_API_KEYS") {
                            None => Ok("unset: no API keys".into()),
                            Some(p) if admins == 0 => Err(anyhow::anyhow!(
                                "{p}: {keys} keys, none admin: /closure, /acl, /team and creating orgs have no caller"
                            )),
                            Some(p) => Ok(format!("{p}: {keys} keys, {admins} admin or provisioner")),
                        },
                    );
                    check(
                        "JWT",
                        match auth.jwt() {
                            None => Ok("no JWT key: no app-minted tokens".into()),
                            Some(j) => j.probe().await,
                        },
                    );
                    check(
                        "AMPUP_MEMORY_OIDC_ISSUER",
                        match auth.oidc() {
                            None => Ok("unset: no server-wide identity provider (orgs may still connect their own)".into()),
                            Some(o) => Ok(format!(
                                "{} discovered; tokens for client {}",
                                o.issuer,
                                if o.audiences.is_empty() { "(any)".to_string() } else { o.audiences.join(", ") }
                            )),
                        },
                    );
                    check(
                        "AMPUP_MEMORY_AUTH0_ISSUER",
                        match auth.auth0() {
                            None => Ok("unset: no sign-in through the platform's Auth0 tenant".into()),
                            Some(a) => Ok(format!(
                                "{} discovered; tokens for client {}, each for the org bound to its Auth0 organization; operators: {}",
                                a.issuer(),
                                a.client_ids().join(", "),
                                a.operators().unwrap_or("none")
                            )),
                        },
                    );
                }
            }
            check(
                "AMPUP_MEMORY_DISABLED_FILE",
                match var("AMPUP_MEMORY_DISABLED_FILE") {
                    None => Err(anyhow::anyhow!(
                        "unset: disabled users are forgotten on restart"
                    )),
                    Some(p) => auth::ClosureStore::with_disabled_file(p.clone().into()).map(|_| p),
                },
            );
            if let Some(p) = var("AMPUP_MEMORY_TEAM_CSV") {
                check(
                    "AMPUP_MEMORY_TEAM_CSV",
                    std::fs::read_to_string(&p)
                        .map_err(|e| anyhow::anyhow!("{p}: {e}"))
                        .and_then(|t| crate::people::team::Team::parse(&t))
                        .map(|t| format!("{p}: {} people", t.people().len())),
                );
            }
        }
        Some(other) => check(
            "identity",
            Err(anyhow::anyhow!("unknown AMPUP_MEMORY_CALLER_IDENTITY {other}")),
        ),
    }
    }
    if let Some(detail) = file_keys {
        // Each key against the directory, as a server here would judge it, less the groups a server gives callers
        // (its `serve` groups, closures pushed while it runs), which only it knows.
        let store = match std::env::var("AMPUP_MEMORY_PLATFORM") {
            Ok(_) => platform::catalog_from_env().await.ok().map(Store::new),
            Err(_) => None,
        };
        let dir = match &store {
            Some(s) => crate::people::directory::Directory::load(s)
                .await
                .ok()
                .map(|d| (s, d)),
            None => None,
        };
        match dir {
            Some((store, dir)) => {
                let through =
                    std::env::var("AMPUP_MEMORY_DIRECTORY").is_ok_and(|v| v == "required");
                let ever = file_keys::ever_directory_keys(store)
                    .await
                    .unwrap_or_default();
                for (k, f) in file_keys::fates(
                    &dir,
                    file_rows,
                    through,
                    |_| vec![],
                    |sha| ever.contains(sha),
                ) {
                    out.push(Check {
                        what: format!("file key {}", k.id),
                        ok: true,
                        warn: true,
                        detail: f.line(&k).trim_start_matches("ALERT ").to_string(),
                    });
                }
            }
            None => out.push(Check {
                what: "file keys".into(),
                ok: true,
                warn: true,
                detail,
            }),
        }
    }
    out.extend(secrets_check().await);
    out
}

/// Orgs' provider client secrets as the directory keeps them: each must open (or be in the environment)
/// here, and none may be in plain text. Only with a catalog configured (`AMPUP_MEMORY_PLATFORM`).
async fn secrets_check() -> Vec<Check> {
    use auth::secret::{KEY_ENV, SecretKey};
    let mut out = Vec::new();
    let key = SecretKey::from_env();
    if std::env::var(KEY_ENV).is_ok_and(|v| !v.is_empty()) || key.is_err() {
        out.push(Check {
            what: KEY_ENV.into(),
            ok: key.is_ok(),
            warn: false,
            detail: match &key {
                Ok(_) => "set: orgs' client secrets are sealed with it".into(),
                Err(e) => format!("{e:#}"),
            },
        });
    }
    if std::env::var("AMPUP_MEMORY_PLATFORM").is_err() {
        return out;
    }
    let dir = match platform::catalog_from_env().await {
        Ok(c) => crate::people::directory::Directory::load(&Store::new(c)).await,
        Err(e) => Err(e),
    };
    match platform::catalog_from_env().await {
        Ok(c) => out.push(match Store::new(c).check_directory().await {
            // A fresh catalog: nothing set up an org yet. Keys files' keys serve as they are.
            Ok(r) if r.snapshot.is_none() && r.events == 0 => Check {
                what: "directory".into(),
                ok: true,
                warn: true,
                detail: "none yet: no orgs, so no org keys or identity providers \
                         (keys files' keys serve as they are)"
                    .into(),
            },
            Ok(r) => Check {
                what: "directory snapshot".into(),
                ok: r.problems.is_empty(),
                warn: false,
                detail: match (&r.snapshot, r.problems.is_empty()) {
                    (_, false) => r.problems.join("; "),
                    (None, true) => {
                        format!("none yet: loading replays the log's {} changes", r.events)
                    }
                    (Some((n, _)), true) => format!(
                        "covers {n} of the log's {} changes, and loads to what replaying the log does",
                        r.events
                    ),
                },
            },
            Err(e) => Check {
                what: "directory snapshot".into(),
                ok: false,
                warn: false,
                detail: format!("{e:#}"),
            },
        }),
        Err(e) => out.push(Check {
            what: "directory snapshot".into(),
            ok: false,
            warn: false,
            detail: format!("{e:#}"),
        }),
    }
    match dir {
        Ok(d) => out.extend(directory_secrets_check(
            &d,
            key.ok().flatten().as_ref(),
            &auth::secret::process_env,
        )),
        Err(e) => out.push(Check {
            what: "directory".into(),
            ok: false,
            warn: false,
            detail: format!("{e:#}"),
        }),
    }
    out
}

/// One check per org whose provider has a client secret: it is a reference this server resolves (a
/// sealed secret that opens with `key`, or an `env:AMPUP_MEMORY_IDP_SECRET_…` set here), never plain text in the directory.
pub fn directory_secrets_check(
    dir: &crate::people::directory::Directory,
    key: Option<&auth::secret::SecretKey>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<Check> {
    use auth::secret::{ENV_PREFIX, KEY_ENV, Stored, resolve, stored};
    let mut out = Vec::new();
    for (org, o) in &dir.orgs {
        let Some(p) = o.provider.as_ref() else {
            continue;
        };
        let Some(s) = p.client_secret.as_deref() else {
            continue;
        };
        use crate::people::directory::ClientType;
        let kind = match p.client_type {
            Some(ClientType::Public) => None,
            None => Some(format!(
                "the client type isn't declared, and its secret is handed to anyone who asks how to sign \
                 in: if the CLI's client is an installed app (Google's), run `ampup-memory auth setup --org {org} \
                 ... --public-client` with the secret; if it is confidential, run it with \
                 --confidential-client and no --client-secret (or register a public client for the CLI)"
            )),
            Some(ClientType::Confidential) => Some(format!(
                "a confidential client's secret is in the directory (it is never handed out): run \
                 `ampup-memory auth setup --org {org} ... --confidential-client` without --client-secret"
            )),
        };
        if let Some(detail) = kind {
            out.push(Check {
                what: format!("{org} client type"),
                ok: false,
                warn: false,
                detail,
            });
        }
        let r = match stored(s) {
            Stored::Plain => Err(anyhow::anyhow!(
                "stored in plain text in the directory, where anyone who can read the bucket reads it: \
                 run `ampup-memory auth setup --org {org} ...` again with the secret (sealed with {KEY_ENV}) \
                 or --client-secret env:{ENV_PREFIX}<NAME>"
            )),
            // A name outside the prefix is refused here as it is when signing in: rerun `auth setup`.
            Stored::Env(n) => resolve(org, s, None, env)
                .map(|_| format!("env:{n}, set here"))
                .map_err(|e| {
                    anyhow::anyhow!("{e:#}: run `ampup-memory auth setup --org {org} ...` again")
                }),
            Stored::Sealed(_) => {
                resolve(org, s, key, env).map(|_| format!("sealed; opens with {KEY_ENV}"))
            }
        };
        out.push(Check {
            what: format!("{org} client secret"),
            ok: r.is_ok(),
            warn: false,
            detail: r.unwrap_or_else(|e| format!("{e:#}")),
        });
    }
    out
}

/// `AMPUP_MEMORY_CALLER_IDENTITY`: one source, or several comma-separated in the order they are tried (the
/// platform's gateway for people, then `token` for service callers: `snowflake,token`, `google,token`).
/// `token_auth` stands in for the `token` source's environment when given (tests, an embedder).
async fn sources_from(
    spec: Option<&str>,
    token_auth: Option<auth::TokenAuth>,
) -> Result<Vec<Identity>> {
    let mut token_auth = token_auth;
    let names: Vec<&str> = match spec {
        None => vec![],
        Some(s) => {
            let names: Vec<&str> = s
                .split(',')
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .collect();
            // Set but naming nothing is a mistake, not "identify nobody": that would serve everyone as one.
            anyhow::ensure!(
                !names.is_empty(),
                "AMPUP_MEMORY_CALLER_IDENTITY is set but names no source"
            );
            names
        }
    };
    // IAP's assertion is read only by `google`: without it the header would be ignored and people refused.
    anyhow::ensure!(names.contains(&"google") || !iap_set(), IAP_WITHOUT_GOOGLE);
    let mut sources = Vec::new();
    for (i, name) in names.iter().enumerate() {
        anyhow::ensure!(
            !names[..i].contains(name),
            "AMPUP_MEMORY_CALLER_IDENTITY names {name} twice"
        );
        sources.push(match *name {
            // One principal for every request: a single person's machine (`serve --local`).
            "fixed" => Identity::Fixed,
            "snowflake" => Identity::Snowflake,
            "google" => Identity::Google {
                iap: auth::Iap::from_env()?,
                bigquery: std::env::var("AMPUP_MEMORY_BIGQUERY_CALLER").ok(),
                // This service's URLs, comma-separated: intact tokens must be minted for one of them.
                audiences: std::env::var("AMPUP_MEMORY_ID_AUDIENCE")
                    .unwrap_or_default()
                    .split(',')
                    .map(|a| a.trim().trim_end_matches('/').to_string())
                    .filter(|a| !a.is_empty())
                    .collect(),
            },
            "token" => Identity::Token(match token_auth.take() {
                Some(a) => a,
                None => token_auth_from_env().await?,
            }),
            other => anyhow::bail!("unknown AMPUP_MEMORY_CALLER_IDENTITY {other}"),
        });
    }
    if let Some(a) = token_auth {
        // Handed a token auth but not named: it is the token source, after any gateway named.
        sources.push(Identity::Token(a));
    }
    if sources.is_empty() {
        sources.push(Identity::Fixed);
    }
    Ok(sources)
}

impl State {
    /// The source a request is identified by, with its credential: the first whose credential it carries.
    /// A bearer goes to `token` when it is an API key or a JWT from one of `token`'s own issuers, else to
    /// `google` when there is one; a request with no credential has no source and is refused.
    fn pick(&self, headers: &hyper::HeaderMap) -> (Option<&Identity>, Option<String>, bool) {
        let bearer = headers
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()?.split_once(' '))
            // Cloud Run lower-cases the scheme ("bearer").
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, t)| t.trim().to_string());
        let snowflake = headers
            .get("sf-context-current-user-token")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let iap = headers
            .get(auth::iap::HEADER)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let google_too = self.google().is_some();
        for src in &self.sources {
            match src {
                Identity::Fixed => return (Some(src), None, false),
                Identity::Snowflake => {
                    if snowflake.is_some() {
                        return (Some(src), snowflake, false);
                    }
                }
                Identity::Token(auth) => {
                    if let Some(t) = &bearer
                        && (!google_too || auth.issues(t))
                    {
                        return (Some(src), bearer, false);
                    }
                }
                Identity::Google { iap: proxy, .. } => {
                    // A person through IAP: the proxy's assertion, whatever bearer the client also sent.
                    if proxy.is_some() && iap.is_some() {
                        return (Some(src), iap, true);
                    }
                    // A bearer the token source issued (a key, its own JWT) is that source's, whatever
                    // the order; anything else is a Google token.
                    if let Some(t) = &bearer
                        && !self.token_auth().is_some_and(|a| a.issues(t))
                    {
                        return (Some(src), bearer, false);
                    }
                }
            }
        }
        (None, None, false)
    }

    fn token_auth(&self) -> Option<&auth::TokenAuth> {
        self.sources.iter().find_map(|i| match i {
            Identity::Token(a) => Some(a),
            _ => None,
        })
    }

    fn google(&self) -> Option<&Identity> {
        self.sources
            .iter()
            .find(|i| matches!(i, Identity::Google { .. }))
    }

    /// No source identifies callers: every request is the one fixed principal.
    fn fixed(&self) -> bool {
        matches!(self.sources.as_slice(), [Identity::Fixed])
    }
}

/// A request the caller can fix; its message goes back to them. Other failures are logged only.
#[derive(Debug)]
struct BadRequest(String);

impl std::fmt::Display for BadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadRequest {}

/// A request this caller may not make; its message goes back to them with a 403.
#[derive(Debug)]
struct Forbidden(String);

impl std::fmt::Display for Forbidden {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Forbidden {}

/// `source_prefix` must be at least this long.
const MIN_PREFIX: usize = 4;

/// `/installations` (public port, an admin API key, or an org's own org-wide ingest key for that org's
/// installations only: the connector service holds just that key for a hosted org): who owns each
/// connector installation, kept in `memory_system.installations`. Body `{"op": ...}`:
/// - `register` `{installation_id, provider, group_ref}`: `group_ref` is `<org>` or `<org>:<user>`; the
///   org must be in the directory once it has any. Registering again exactly so changes nothing; an
///   installation's owner never changes and a revoked one is never registered again (409).
/// - `revoke` `{installation_id}`: 404 when it was never registered; revoking twice changes nothing.
/// - `register` and `revoke` take `on_behalf_of`: the person the caller (a service that checked them)
///   acts for. It is recorded beside the key, never in its place (`registered_for`, not `registered_by`).
/// - `get` `{installation_id}`: 404 when it was never registered.
/// - `list` `{org?}`: every installation, or those of one org.
///
/// Answers `{"installation": ...}` (`list`: `{"installations": [...]}`), `revoked_at` set once revoked.
/// Reads are fresh: a registration on one server is seen at once on every other.
///
/// With `only_org` (an org's ingest key): `register` only under that org, `list` only that org, and
/// `get`/`revoke` of another org's installation answer 404, as for one never registered.
async fn installation_op(
    state: &State,
    actor: &str,
    only_org: Option<&str>,
    body: &[u8],
) -> Result<Value> {
    use crate::people::installations::{self as inst, Refused};
    let req: Value =
        serde_json::from_slice(body).map_err(|_| BadRequest("body is not JSON".into()))?;
    let field = |k: &str| -> Result<String> {
        req[k]
            .as_str()
            .map(String::from)
            .ok_or_else(|| BadRequest(format!("{k} is required")).into())
    };
    let store = state.store.read().unwrap().clone();
    let op = req["op"].as_str().unwrap_or_default();
    let on_behalf_of = match req.get("on_behalf_of") {
        None | Some(Value::Null) => None,
        Some(Value::String(who)) if !who.trim().is_empty() && who.len() <= 200 => {
            Some(who.trim().to_string())
        }
        Some(_) => return Err(BadRequest("on_behalf_of is 1 to 200 characters".into()).into()),
    };
    // The org an installation belongs to, by its group_ref; None for one that names no org.
    let org_of = |group_ref: &str| inst::parse_group_ref(group_ref).map(|(o, _)| o.to_string());
    let other_org =
        |group_ref: &str| only_org.is_some_and(|o| org_of(group_ref).as_deref() != Some(o));
    match op {
        "register" | "revoke" => {
            let id = field("installation_id")?;
            let (provider, group_ref) = if op == "register" {
                (field("provider")?, field("group_ref")?)
            } else {
                Default::default()
            };
            if let Some(o) = only_org
                && op == "register"
                && other_org(&group_ref)
            {
                return Err(Forbidden(format!(
                    "an ingest key of {o} registers only {o}'s installations"
                ))
                .into());
            }
            let known_orgs: Option<Vec<String>> = if op == "register" {
                let dir = crate::people::directory::Directory::load(&store).await?;
                // Only the default org: this deployment has no directory, and orgs are its callers' own.
                (dir.orgs.len() > 1).then(|| dir.orgs.keys().cloned().collect())
            } else {
                None
            };
            store
                .append_installations_with(|current| {
                    // Another org's installation says nothing to an org's key, not even who owns
                    // it: revoking it reads as never registered, registering it as taken.
                    if let Some(i) = current.get(&id)
                        && other_org(&i.group_ref)
                    {
                        return Err(match op {
                            "register" => Refused::Conflict(format!(
                                "installation {id} can't be registered here"
                            )),
                            _ => Refused::NotFound(format!("installation {id} is not registered")),
                        });
                    }
                    let mut events = match op {
                        "register" => inst::plan_register(
                            current,
                            known_orgs.as_deref(),
                            actor,
                            &id,
                            &provider,
                            &group_ref,
                        ),
                        _ => inst::plan_revoke(current, actor, &id),
                    }?;
                    for e in &mut events {
                        e.on_behalf_of.clone_from(&on_behalf_of);
                    }
                    Ok(events)
                })
                .await?;
            let now = inst::fold(&store.installation_events().await?);
            // This server's own write is read back at once: `invalidate` dropped its cached rows.
            let i = now
                .get(&id)
                .context("installation written but not read back")?;
            Ok(json!({"installation": i}))
        }
        "get" => {
            let id = field("installation_id")?;
            let now = inst::fold(&store.installation_events().await?);
            match now.get(&id).filter(|i| !other_org(&i.group_ref)) {
                Some(i) => Ok(json!({"installation": i})),
                None => {
                    Err(Refused::NotFound(format!("installation {id} is not registered")).into())
                }
            }
        }
        "list" => {
            let org = req["org"].as_str();
            if let Some(o) = only_org
                && org != Some(o)
            {
                return Err(Forbidden(format!(
                    "an ingest key of {o} lists only {o}'s installations: send org"
                ))
                .into());
            }
            // `held: true` asks for a count shown to a person (a plan's connected apps), read from the cached table
            // (`Store::installation_events_held`): a change on another server shows within the hard staleness limit.
            // Without it a list is read as the table is now, as `get`, `register` and `revoke` are, for a caller that
            // acts on what it lists or shows a change it just made.
            let events = if req["held"] == true {
                *state.installations_listed_at.lock().unwrap() = Some(Instant::now());
                store.installation_events_held().await?
            } else {
                store.installation_events().await?
            };
            crate::phases::mark("installations read");
            let now = inst::fold(&events);
            let list: Vec<_> = now
                .values()
                .filter(|i| {
                    org.is_none_or(|o| {
                        inst::parse_group_ref(&i.group_ref).is_some_and(|(g, _)| g == o)
                    })
                })
                .collect();
            Ok(json!({"installations": list}))
        }
        _ => Err(BadRequest("op is register, revoke, get or list".into()).into()),
    }
}

/// Who may use `/installations`: an admin API key (any org), or an org's own org-wide ingest key from
/// the directory, which then acts on that org's installations alone (the org is returned). A team's
/// ingest key, a writer or reader key, and a person's sign-in are refused.
async fn installations_caller(
    state: &State,
    token: Option<&str>,
) -> Result<(String, Option<String>)> {
    let admin = require_admin(state, token).await;
    let Some(token) = token.filter(|t| t.starts_with(auth::KEY_PREFIX)) else {
        return admin.map(|a| (a, None));
    };
    if let Ok(a) = admin {
        return Ok((a, None));
    }
    anyhow::ensure!(
        state.token_auth().is_some(),
        "this needs AMPUP_MEMORY_CALLER_IDENTITY=token"
    );
    let d = directory_auth(state, true).await?;
    // As `request_principal` resolves it: a bearer the directory holds is that org key, whatever a keys file
    // says; a non-admin file key the directory doesn't hold is bound to no org, so it manages none.
    let c = auth::org_key_caller(token, &d.keys)?;
    let k = c.key.as_ref().context("not an org key")?;
    anyhow::ensure!(
        k.role == crate::people::directory::KeyRole::Ingest
            && k.team.is_none()
            && k.sources.is_empty(),
        "{} is a {} key{}: only an admin key or an org's own ingest key manages installations",
        k.user(),
        k.role.as_str(),
        if k.team.is_some() {
            " of a team"
        } else if !k.sources.is_empty() {
            " for some sources"
        } else {
            ""
        }
    );
    sync_closures(state).await?;
    anyhow::ensure!(!state.closures.any_disabled(&c.aliases), "user is disabled");
    state.key_used(k);
    Ok((c.user, Some(k.org.clone())))
}

/// The caller must hold an admin API key (token identity only).
async fn require_admin(state: &State, token: Option<&str>) -> Result<String> {
    let Some(auth) = state.token_auth() else {
        anyhow::bail!("this needs AMPUP_MEMORY_CALLER_IDENTITY=token");
    };
    let c = auth
        .authenticate(token.ok_or_else(|| anyhow::anyhow!("no token"))?)
        .await?;
    anyhow::ensure!(c.admin, "not an admin key");
    sync_closures(state).await?;
    anyhow::ensure!(!state.closures.any_disabled(&c.aliases), "user is disabled");
    Ok(c.user)
}

/// The episodes a source change names: exactly one of `episode_id`, `source` or `source_prefix`. Also
/// returns which one and its value, for the log.
fn episode_target(req: &Value) -> Result<(crate::AclTarget, &'static str, &str)> {
    let named: Vec<(&str, &str)> = ["episode_id", "source", "source_prefix"]
        .into_iter()
        .filter_map(|k| Some((k, req[k].as_str()?)))
        .collect();
    let [(kind, name)] = named.as_slice() else {
        return Err(
            BadRequest("name exactly one of episode_id, source, source_prefix".into()).into(),
        );
    };
    // A short prefix sweeps up whole sources by accident.
    if name.is_empty() || (*kind == "source_prefix" && name.len() < MIN_PREFIX) {
        return Err(BadRequest(format!(
            "{kind} is too short (at least {MIN_PREFIX} characters)"
        ))
        .into());
    }
    let target = match *kind {
        "episode_id" => crate::AclTarget::Episode(name.to_string()),
        "source" => crate::AclTarget::Source(name.to_string()),
        _ => crate::AclTarget::SourcePrefix(name.to_string()),
    };
    Ok((target, kind, name))
}

/// `/retract` (public port): the source deleted some records (a Slack message, a CRM record), or replaced one
/// with a new version. Body: `{"source_prefix" | "source" | "episode_id": "..."}`, or
/// `{"source": "...", "except": [episode ids]}`. In the org or team the caller selects (`x-memstore-org`,
/// `x-memstore-team`; else the caller's own, or the operator's served scope). Every episode named is retracted
/// for every reader and at every time, from their next read, with every fact citing it; facts other episodes
/// wrote stay. A plain `source` or `episode_id` also holds for that record arriving again later (a late
/// retry stays retracted); `except` retracts the source's other versions as they are now and keeps the ones
/// named, so a record re-sent with a new body keeps its new version and every later one. A retraction is a
/// delete, for good: what it names never comes back, also the versions a newer one had superseded (which
/// `/ingest` would otherwise bring back when written again). Replaying a delete retracts nothing.
///
/// `{"source_prefix": "...", "hold": false}` deletes the same way but holds nothing back: a source the org
/// removed and later added back. What the prefix names is gone now, with the facts citing it, and a purge
/// deletes it, but the same record written again later (the same source and body) is current again. Only a
/// prefix may opt out (`hold` defaults to `true`, and with `source` or `episode_id` it may only be `true`), and
/// a delete for good that names an episode, before or after, still holds.
///
/// The operator's admin key and an org's admins may retract anything in the scope. An org's `ingest` key may
/// retract in its own scope only what it could write (`limited`): one exact source, one episode that exists,
/// or a source prefix that names at least a family and something in it (`<kind>:<more>`, never a bare `""` or
/// `slack:`: [`narrow_prefix`]), so a connector removed from the org takes what it wrote. Never under a source
/// the server owns ([`RESERVED_SOURCES`]), and never outside its source prefixes if it has them. Nor does it
/// place a standing delete: a plain `source` no episode has yet retracts nothing and holds nothing back (an
/// admin may still pre-block one), and a prefix, from anyone, takes only what exists now (a prefix with no
/// episodes retracts 0). Answers `{"retracted": n, "episode_ids": [...]}`; an ingest key, which reads nothing,
/// gets only the count.
async fn retract(
    state: &State,
    scope: &Scope,
    actor: &str,
    body: &[u8],
    limited: Option<&auth::OrgKey>,
) -> Result<Value> {
    let req: Value =
        serde_json::from_slice(body).map_err(|_| BadRequest("body is not JSON".into()))?;
    let (mut target, kind, name) = episode_target(&req)?;
    let name = name.to_string();
    let hold = match &req["hold"] {
        Value::Null => true,
        Value::Bool(h) => *h,
        _ => return Err(BadRequest("hold is true or false".into()).into()),
    };
    if !hold && kind != "source_prefix" {
        return Err(BadRequest(
            "hold: false is for a source_prefix: a source or an episode deleted is deleted for good"
                .into(),
        )
        .into());
    }
    match &req["except"] {
        Value::Null => {}
        Value::Array(a) if kind == "source" => {
            let keep = a
                .iter()
                .map(|e| e.as_str().map(String::from))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| BadRequest("except is a list of episode ids".into()))?;
            target = crate::AclTarget::SourceExcept {
                source: name.clone(),
                keep,
            };
        }
        _ => {
            return Err(
                BadRequest("except is a list of episode ids, sent with source".into()).into(),
            );
        }
    }
    let store = state.store.read().unwrap().clone();
    if let Some(key) = limited {
        let refuse = |m: String| -> anyhow::Error { Forbidden(m).into() };
        match &target {
            crate::AclTarget::SourcePrefix(p) if !narrow_prefix(p) => {
                return Err(refuse(format!(
                    "an ingest key retracts by a prefix that names a source family and something in it \
                     (<kind>:<more>), not {p:?}: a wider one is for an admin"
                )));
            }
            crate::AclTarget::Source(s)
            | crate::AclTarget::SourceExcept { source: s, .. }
            | crate::AclTarget::SourcePrefix(s)
                if reserved_source(s) =>
            {
                return Err(refuse(format!(
                    "{} sources are the server's own: an ingest key retracts only what it may write",
                    RESERVED_SOURCES.join(", ")
                )));
            }
            // A prefix is within the key's sources when everything under it is: it starts with one of them.
            crate::AclTarget::Source(s)
            | crate::AclTarget::SourceExcept { source: s, .. }
            | crate::AclTarget::SourcePrefix(s)
                if !key.may_write_source(s) =>
            {
                return Err(refuse(format!(
                    "key {} retracts only sources under {}",
                    key.name,
                    key.sources.join(", ")
                )));
            }
            // No standing delete from an ingest key: a source with no episode here yet retracts nothing,
            // and stays writable. A version a newer one superseded is here: written again it would be current.
            crate::AclTarget::Source(s) => {
                if !store
                    .current_episodes(scope)
                    .await?
                    .values()
                    .any(|e| &e.source == s)
                    && !store
                        .visibility(scope, crate::MAIN)
                        .await?
                        .superseded()
                        .values()
                        .any(|source| source == s)
                {
                    eprintln!(
                        "retract by {actor} in {scope}: source {s:?}: no episodes, nothing held back"
                    );
                    return Ok(json!({"retracted": 0}));
                }
            }
            // An id it may write: one that is here now (current, or a version a newer one superseded), under
            // a source it could have written. One that isn't gets the same answer whether it exists or not.
            crate::AclTarget::Episode(id) => {
                let source = match store.current_episodes(scope).await?.remove(id) {
                    Some(e) => Some(e.source),
                    None => store
                        .visibility(scope, crate::MAIN)
                        .await?
                        .superseded()
                        .get(id)
                        .cloned(),
                };
                let ok = source.is_some_and(|s| !reserved_source(&s) && key.may_write_source(&s));
                if !ok {
                    return Err(refuse(format!("no episode {id} this key may retract here")));
                }
            }
            _ => {}
        }
    }
    let ids = match hold {
        true => store.retract_episodes(scope, actor, &target).await?,
        false => store.retract_released(scope, actor, &name).await?,
    };
    eprintln!(
        "retract by {actor} in {scope}: {kind} {name:?}{}: {} episodes",
        if hold { "" } else { ", held back for nothing" },
        ids.len()
    );
    Ok(match limited {
        Some(_) => json!({"retracted": ids.len()}),
        None => json!({"retracted": ids.len(), "episode_ids": ids}),
    })
}

/// `/acl` (public port, an admin API key): the source changed who may read some episodes (a Slack channel
/// went private, a record was reassigned). Body: `{"source_prefix" | "source" | "episode_id": "...",
/// "acl": ["group:o1.slack.C09"]}`. The new ACL replaces the old one on every episode named; readers it
/// leaves out lose them on their next read. Answers `{"changed": n}`; replaying a change changes nothing.
/// `/acl`: who reads `scope`'s episodes from a source (or a source family, or one episode) from now on, for every
/// version of them. `limited`: an org's ingest key changing its own memory's, which names only a source or a narrow
/// source family it may write (never one episode, nor the server's own sources), as its `/retract` does: no more than
/// it could do by writing those episodes again with other readers.
async fn change_acl(
    state: &State,
    scope: &Scope,
    body: &[u8],
    limited: Option<&auth::OrgKey>,
) -> Result<Value> {
    let req: Value =
        serde_json::from_slice(body).map_err(|_| BadRequest("body is not JSON".into()))?;
    let (target, kind, name) = episode_target(&req)?;
    if let Some(key) = limited {
        let refuse = |m: String| -> anyhow::Error { Forbidden(m).into() };
        match &target {
            crate::AclTarget::SourcePrefix(p) if !narrow_prefix(p) => {
                return Err(refuse(format!(
                    "an ingest key changes readers by a prefix that names a source family and something in it \
                     (<kind>:<more>), not {p:?}: a wider one is for an admin"
                )));
            }
            // Never what the server files itself: agents' notes and people's sessions, goals, skills, advice, and
            // its dreams', conflicts' and traces' records ([`RESERVED_SOURCES`], [`ENGINE_SOURCES`]).
            crate::AclTarget::Source(s) | crate::AclTarget::SourcePrefix(s)
                if reserved_source(s) || engine_source(s) =>
            {
                return Err(refuse(format!(
                    "{s:?} is under a source the server files itself ({}, {}): an ingest key changes readers only \
                     of what it may write",
                    RESERVED_SOURCES.join(", "),
                    ENGINE_SOURCES.join(", ")
                )));
            }
            crate::AclTarget::Source(s) | crate::AclTarget::SourcePrefix(s)
                if !key.may_write_source(s) =>
            {
                return Err(refuse(format!(
                    "key {} changes readers only of sources under {}",
                    key.name,
                    key.sources.join(", ")
                )));
            }
            crate::AclTarget::Source(_) | crate::AclTarget::SourcePrefix(_) => {}
            _ => {
                return Err(refuse(
                    "an ingest key changes readers of a source or a source family, not one episode"
                        .into(),
                ));
            }
        }
    }
    let acl: Vec<String> = req["acl"]
        .as_array()
        .ok_or_else(|| BadRequest("acl is a list of entries".into()))?
        .iter()
        .map(|e| e.as_str().map(String::from))
        .collect::<Option<_>>()
        .ok_or_else(|| BadRequest("acl entries are strings".into()))?;
    // Making episodes readable by everyone is never a source change; a source names its own readers.
    if acl.is_empty() || acl.iter().any(|e| e == "*") {
        return Err(BadRequest("acl names its readers: at least one, and not *".into()).into());
    }
    let store = state.store.read().unwrap().clone();
    // An entry the engine doesn't accept is the caller's mistake; anything else is ours, and stays in the log.
    let changed = store
        .change_acl(scope, "acl-feed", &target, &acl)
        .await
        .map_err(|e| match e.to_string().starts_with("invalid ACL entry") {
            true => BadRequest(e.to_string()).into(),
            false => e,
        })?;
    eprintln!("acl change in {scope}: {kind} {name:?} -> {acl:?}: {changed} episodes");
    Ok(json!({"changed": changed}))
}

/// `/ingest` (public port): a connector writes source records as episodes into `scope`. The operator's
/// admin API key writes into the org or team it selects (else the served scope); an org's `ingest` key
/// into its own org's or team's memory. Body:
/// `{"episodes": [{"source", "occurred_at" (micros), "acl": [...], "about"?: [...], "index_text"?, "document"?, "body"}]}`,
/// at most 500. All of them commit together, or none do, but for one that would let others read what only one
/// person did where facts on owned entities cite it: it waits for those owners, left out and named in
/// `held_for_owners`. Episode ids hash the source and the body
/// ([`Episode::sourced`]), so a retried batch commits the same episodes again and readers see each once,
/// while the same text from two sources stays two episodes with their own ACLs. An org's key may not
/// write a source or a document key the server owns ([`RESERVED_SOURCES`], [`RESERVED_DOCUMENTS`]): it would
/// replace the server's own episode, or a goal's document. The operator's key may. A key held to source
/// prefixes (`memstore apikey sources`) writes only sources under them: one outside refuses the whole batch
/// (403). An episode sent with `"replaces_source": true` retires its source's other versions once the batch
/// commits ([`Store::supersede`]), every such source in one more commit. Retired isn't deleted: a version
/// written again later (a record back to an earlier text) is current again, and retires what was current. A
/// version a delete names (`/retract`) stays gone. Where retiring needs entity owners' approval, the older
/// versions stay current and the sources are named in `supersede_held_for_owners`: the batch still committed, so
/// the answer is still 200. Answers `{"committed": n, "episode_ids": [...]}` in request order, and
/// `"retired": n` when an episode replaced its source.
async fn ingest_episodes(
    state: &State,
    scope: &Scope,
    actor: &str,
    body: &[u8],
    key: Option<&auth::OrgKey>,
    platform: bool,
    local: bool,
) -> Result<Value> {
    // An org's key, a platform for its tenant, or a local server's one caller: a service writing records, held off
    // the server's own sources.
    let org_key = key.is_some() || platform || local;
    let bad = |m: String| -> anyhow::Error { BadRequest(m).into() };
    let req: Value = serde_json::from_slice(body).map_err(|_| bad("body is not JSON".into()))?;
    let items = req["episodes"]
        .as_array()
        .ok_or_else(|| bad("episodes is a list".into()))?;
    if items.is_empty() || items.len() > MAX_INGEST_EPISODES {
        return Err(bad(format!(
            "episodes holds 1 to {MAX_INGEST_EPISODES} entries, got {}",
            items.len()
        )));
    }
    let strings = |v: &Value, k: &str, i: usize| -> Result<Vec<String>> {
        match v {
            Value::Null => Ok(vec![]),
            Value::Array(a) => a
                .iter()
                .map(|e| e.as_str().map(String::from))
                .collect::<Option<_>>()
                .ok_or_else(|| bad(format!("episodes[{i}].{k} entries are strings"))),
            _ => Err(bad(format!("episodes[{i}].{k} is a list"))),
        }
    };
    let mut episodes = Vec::with_capacity(items.len());
    let mut sizes = Vec::with_capacity(items.len());
    let mut replaces = std::collections::BTreeSet::new();
    let mut redacted = crate::pii::Found::default();
    let pii_store = state.store.read().unwrap().clone();
    let pii = pii_store.directory().await?.dir.redacts_pii(scope);
    for (i, e) in items.iter().enumerate() {
        let source = e["source"].as_str().unwrap_or_default();
        let text = e["body"].as_str().unwrap_or_default();
        sizes.push(text.len());
        if source.is_empty() || text.is_empty() {
            return Err(bad(format!("episodes[{i}] needs a source and a body")));
        }
        if let Some(k) = key
            && !k.may_write_source(source)
        {
            return Err(Forbidden(format!(
                "episodes[{i}].source {source:?}: key {} writes only sources under {}",
                k.name,
                k.sources.join(", ")
            ))
            .into());
        }
        match &e["replaces_source"] {
            Value::Null | Value::Bool(false) => {}
            Value::Bool(true) => {
                replaces.insert(source.to_string());
            }
            _ => {
                return Err(bad(format!(
                    "episodes[{i}].replaces_source is true or false"
                )));
            }
        }
        if org_key && reserved_source(source) {
            return Err(bad(format!(
                "episodes[{i}].source: {} sources are the server's own (agents' notes, goals, compiled skills, imported skills, advice)",
                RESERVED_SOURCES.join(", ")
            )));
        }
        let occurred_at = e["occurred_at"]
            .as_i64()
            .filter(|t| *t > 0)
            .ok_or_else(|| {
                bad(format!(
                    "episodes[{i}].occurred_at is microseconds since the epoch"
                ))
            })?;
        // An org's key can't date a record far ahead: the newest version of a document is the one read, so
        // one dated years out would outrank every later write of it.
        if org_key && occurred_at > crate::now_micros() + MAX_INGEST_AHEAD_US {
            return Err(bad(format!(
                "episodes[{i}].occurred_at is in the future: at most a day ahead"
            )));
        }
        let mut acl = strings(&e["acl"], "acl", i)?;
        // A local server's one caller reads all of it, as its `/remember` writes: everyone who reads it, by default.
        if local && acl.is_empty() {
            acl = vec!["*".to_string()];
        }
        // A source names its own readers: never nobody, and never everyone (but on a local server, whose readers
        // are its one caller and the keys it made).
        if acl.is_empty() || !local && acl.iter().any(|a| a == "*") {
            return Err(bad(format!(
                "episodes[{i}].acl names its readers: at least one, and not *"
            )));
        }
        // Personal identifiers go before the id is made and the text stored, extracted or indexed.
        let text = if pii {
            let (t, found) = crate::pii::redact(text);
            found.count();
            redacted.add(&found);
            std::borrow::Cow::Owned(t)
        } else {
            std::borrow::Cow::Borrowed(text)
        };
        // Ids cover the source: one source's record can never take over another's ACL.
        let mut ep = Episode::sourced(source, text.as_bytes(), &[]);
        ep.occurred_at = occurred_at;
        ep.acl = acl;
        ep.about = strings(&e["about"], "about", i)?;
        ep.index_text = e["index_text"].as_bool().unwrap_or(true);
        ep.document = match &e["document"] {
            Value::Null => None,
            Value::String(d) if !d.is_empty() => Some(d.clone()),
            _ => return Err(bad(format!("episodes[{i}].document is a non-empty string"))),
        };
        if org_key && ep.document.as_deref().is_some_and(reserved_document) {
            return Err(bad(format!(
                "episodes[{i}].document: documents under {} are the server's own (goals, their skills, advice)",
                RESERVED_DOCUMENTS.join(", ")
            )));
        }
        // Every episode is of a type that claims its source and reads its body; one that isn't refuses the
        // whole batch, before anything is committed.
        crate::episode_types::check(&ep).map_err(|e| bad(format!("episodes[{i}]: {e:#}")))?;
        episodes.push(ep);
    }
    // The episodes hold all the request said: its parsed form goes now, not after the commit it would wait through.
    drop(req);
    let store = state.store.read().unwrap().clone();
    // The first write to a fresh deployment creates its tables; a failure is retried on the next one. An
    // org's or team's scope was made when the request resolved it.
    if *scope == state.scope {
        state
            .scope_ready
            .get_or_try_init(|| store.ensure_scope(&state.scope))
            .await?;
    }
    // An entry the engine doesn't accept (an ACL entry, an episode's type, an `about` id the scope's schema has
    // no type for) is the caller's mistake; anything else is ours. The episode cap (`workspace::check_write`) is
    // the commit's, on this scope.
    let refused = |e: anyhow::Error| {
        let m = e.to_string();
        match m.starts_with("invalid ACL entry")
            || m.starts_with(crate::episode_types::REFUSED)
            || e.is::<crate::AboutRefused>()
        {
            true => bad(m),
            false => e,
        }
    };
    // An episode recommitted so that others may read what only one person did, where facts on owned entities
    // cite it, waits for those owners (`governance::private_episodes`): left out, and named in the answer, so
    // the rest of the batch still lands (a connector drops a batch it gets a 4xx for).
    let mut held: Vec<Episode> = Vec::new();
    // What main holds already just as sent (a connector sending its records again) isn't written again: taken,
    // with nothing to write. Each write of one would make the next read look again at what it holds.
    let as_is = store.held_as_is(scope, &episodes, &replaces).await?;
    let (same, episodes): (Vec<Episode>, Vec<Episode>) = episodes
        .into_iter()
        .partition(|e| as_is.same.contains(&e.episode_id));
    // Shared with the commit queue while they wait their turn, not copied into it.
    let mut episodes: std::sync::Arc<[Episode]> = episodes.into();
    if !episodes.is_empty()
        && let Err(e) = store
            .commit_shared(scope, actor, episodes.clone(), &[])
            .await
    {
        if !crate::governance::OwnerApprovalRequired::refused(&e) {
            return Err(refused(e));
        }
        let mut landed = Vec::with_capacity(episodes.len());
        for ep in episodes.iter() {
            match store
                .commit(scope, actor, std::slice::from_ref(ep), &[])
                .await
            {
                Ok(_) => landed.push(ep.clone()),
                Err(e) if crate::governance::OwnerApprovalRequired::refused(&e) => {
                    held.push(ep.clone())
                }
                Err(e) => return Err(refused(e)),
            }
        }
        episodes = landed.into();
        // The readers a held one drops lose it now; only the widening waits.
        if !held.is_empty() {
            store.revoke_held(scope, actor, &held).await?;
        }
    }
    eprintln!(
        "ingest by {actor} into {scope}: {} episodes, {} held already as sent",
        episodes.len(),
        same.len()
    );
    crate::usage::METER.ingested(scope.org_name(), sizes);
    let mut out = json!({
        "committed": episodes.len() + same.len(),
        "episode_ids": episodes.iter().chain(&same).map(|e| e.episode_id.as_str()).collect::<Vec<_>>(),
    });
    if redacted.total() > 0 {
        out["redacted"] = json!(redacted.0);
    }
    if !held.is_empty() {
        eprintln!(
            "ingest by {actor} into {scope}: {} episodes wait for their facts' owners: {}",
            held.len(),
            held.iter()
                .map(|e| e.episode_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        out["held_for_owners"] = json!(
            held.iter()
                .map(|e| e.episode_id.as_str())
                .collect::<Vec<_>>()
        );
    }
    // A source whose every version in the batch main held already as sent, and that has no other version current
    // there, has nothing to retire.
    let asked_to_retire = !replaces.is_empty();
    replaces.retain(|source| {
        let sent: std::collections::HashSet<&String> = episodes
            .iter()
            .chain(&held)
            .chain(&same)
            .filter(|e| &e.source == source)
            .map(|e| &e.episode_id)
            .collect();
        let all_same = episodes.iter().chain(&held).all(|e| &e.source != source);
        !all_same
            || as_is
                .current
                .get(source)
                .is_none_or(|c| c.iter().any(|e| !sent.contains(e)))
    });
    if asked_to_retire && replaces.is_empty() {
        out["retired"] = json!(0);
    }
    if !replaces.is_empty() {
        // Each source was checked above (the key's prefixes, the server's own families), and the scope is
        // the batch's: retiring its older versions retires nothing the batch couldn't have written. Every
        // version in the batch stays, so two sent together don't retire each other; one retired before is
        // current again from the batch's commit.
        let targets: Vec<crate::AclTarget> = replaces
            .iter()
            .map(|source| crate::AclTarget::SourceExcept {
                // A held version is current still, and one main held already as sent stays so: each is kept
                // too, not retired by its own batch.
                keep: episodes
                    .iter()
                    .chain(&held)
                    .chain(&same)
                    .filter(|e| &e.source == source)
                    .map(|e| e.episode_id.clone())
                    .collect(),
                source: source.clone(),
            })
            .collect();
        // Retiring a version that facts on owned entities cite, or that ended them, needs those facts' owners (a
        // replacement is semantic, not an erasure: `governance_impact`), so main refuses the retirement without
        // their approved proposal. The batch has committed by then: a 409 told the connector it wasn't written,
        // and it sent the same batch again, refused the same way each time. The older versions stay current,
        // named in `supersede_held_for_owners`, and the source's next version tries again.
        match store.supersede(scope, actor, &targets).await {
            Ok(retired) => {
                eprintln!(
                    "ingest by {actor} into {scope}: retired {} older versions of {} sources",
                    retired.len(),
                    targets.len()
                );
                out["retired"] = json!(retired.len());
            }
            Err(e) if crate::governance::OwnerApprovalRequired::refused(&e) => {
                eprintln!(
                    "ingest by {actor} into {scope}: older versions of {} sources wait for the owners: {}",
                    replaces.len(),
                    replaces
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                out["retired"] = json!(0);
                out["supersede_held_for_owners"] = json!(replaces);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// How far ahead of now an org's key may date an episode: clock skew and time zones, not years.
const MAX_INGEST_AHEAD_US: i64 = 24 * 3600 * 1_000_000;

/// Source families the server writes itself and reads back as its own: agents' notes and closures
/// (`mcp:remember_memory:<author>:...`), goals (`goal:<id>`), compiled skills (`compile:skills`) and learned
/// advice (`advice:learn`), and what extraction met that the schema has no type for (`schema-growth:`). An org's
/// key may not ingest under them: with the same body its episode would be the server's (ids hash source and
/// body, and the newest ACL row wins), and the server would take it for its own. Any `mcp:` source is
/// refused, not just the tool it names today.
const RESERVED_SOURCES: [&str; 6] = [
    "mcp:",
    "goal:",
    "compile:",
    "advice:",
    crate::skill_review::IMPORT_SOURCE,
    crate::episode_types::SCHEMA_GROWTH_SOURCE,
];

/// Document keys the server writes itself: goals (`goals/`, from before they were retired), compiled skills and their AIP graphs
/// ([`crate::compile::SKILLS`], [`crate::compile::AIP`]) and the candidates not served yet ([`crate::compile::CANDIDATES`]), learned advice ([`crate::advice::PREFIX`]), which
/// `get_advice` serves as the scope's own, people's profiles and the retired notes dream's records ([`crate::profile::PREFIX`],
/// [`crate::notes_dream::PREFIX`]), sessions' transcripts ([`crate::transcripts::PREFIX`]), and what extraction met that
/// the schema has no type for ([`crate::schema_growth::DOC`]), the revisions proposed for a repository's skills
/// ([`crate::skill_review::PROPOSALS`]), and the skills its people imported ([`crate::skill_review::IMPORTED`]: only
/// `/skills/review`'s `import` writes one).
const RESERVED_DOCUMENTS: [&str; 12] = [
    "goals/",
    crate::skill_review::PROPOSALS,
    crate::skill_review::IMPORTED,
    crate::compile::SKILLS,
    crate::compile::CANDIDATES,
    crate::compile::AIP,
    crate::advice::PREFIX,
    crate::advice::MINE,
    crate::profile::PREFIX,
    crate::transcripts::PREFIX,
    crate::notes_dream::PREFIX,
    crate::schema_growth::DOC,
];

/// The largest version of a starter document a note may write (the hooks send files of up to this).
const STARTER_MAX_BYTES: usize = 64 * 1024;

/// Whether an ingest key's `/retract` prefix is narrow enough: a source family and something in it
/// (`<kind>:<more>`, as `sentry:acme/api/` or `github:acme/app#`), so it never names a whole org (`""`) or a
/// whole connector (`slack:`). Every source under it is in that family, so [`reserved_source`] on the prefix
/// decides for all of them.
fn narrow_prefix(prefix: &str) -> bool {
    prefix
        .split_once(':')
        .is_some_and(|(kind, more)| !kind.trim().is_empty() && !more.trim().is_empty())
}

/// Source families the server files its own records under besides [`RESERVED_SOURCES`]: dreams' links
/// ([`crate::dream::SOURCE`]), conflicts' records ([`crate::conflicts::SOURCE`]) and advice traces
/// ([`crate::advice_traces::SOURCE`]). No ingested record is under them.
const ENGINE_SOURCES: [&str; 3] = [
    crate::dream::SOURCE,
    crate::conflicts::SOURCE,
    crate::advice_traces::SOURCE,
];

/// The most sources one `forget_source` names (as many as one `/ingest` batch writes).
const MAX_FORGET_SOURCES: usize = MAX_INGEST_EPISODES;

/// What a `forget_source` names, and how its audit names that: a `source_prefix` naming a source family and something
/// in it (`<kind>:<more>`, [`narrow_prefix`]: never a whole org or a whole connector), or `sources`, a list of exact
/// sources. Never under a source the server files itself ([`RESERVED_SOURCES`], [`ENGINE_SOURCES`]): its notes,
/// sessions, goals, skills and advice go by their own ways (`forget_memory`, `forget_user`, retention).
fn forget_source_targets(req: &Value) -> Result<(Vec<crate::AclTarget>, String)> {
    use crate::people::directory::Invalid;
    let engine = |s: &str| {
        reserved_source(s)
            || s.split_once(':').is_some_and(|(f, _)| {
                let f = f.trim().to_ascii_lowercase();
                ENGINE_SOURCES.iter().any(|e| e.trim_end_matches(':') == f)
            })
    };
    let refuse_engine = |s: &str| -> Result<()> {
        match engine(s) {
            true => Err(Invalid(format!(
                "{s:?} is under a source the server files itself ({}, {}): those go by their own ways (forget_memory, forget_user, retention)",
                RESERVED_SOURCES.join(", "),
                ENGINE_SOURCES.join(", ")
            ))
            .into()),
            false => Ok(()),
        }
    };
    match (&req["source_prefix"], &req["sources"]) {
        (Value::String(p), Value::Null) => {
            if !narrow_prefix(p) {
                return Err(Invalid(format!(
                    "source_prefix names a source family and something in it (<kind>:<more>, as doc:policy/), not {p:?}: a whole connector is too wide to delete by accident"
                ))
                .into());
            }
            refuse_engine(p)?;
            Ok((
                vec![crate::AclTarget::SourcePrefix(p.clone())],
                format!("prefix {p:?}"),
            ))
        }
        (Value::Null, Value::Array(a)) => {
            if a.is_empty() || a.len() > MAX_FORGET_SOURCES {
                return Err(Invalid(format!(
                    "sources lists 1 to {MAX_FORGET_SOURCES} sources, got {}",
                    a.len()
                ))
                .into());
            }
            let mut out = Vec::with_capacity(a.len());
            for s in a {
                let s = s
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| Invalid("sources are non-empty strings".into()))?;
                refuse_engine(s)?;
                out.push(crate::AclTarget::Source(s.to_string()));
            }
            Ok((out, format!("{} sources", a.len())))
        }
        _ => Err(Invalid(
            "name exactly one of source_prefix (<kind>:<more>) or sources (a list of exact sources)".into(),
        )
        .into()),
    }
}

/// Whether `source` is in a family the server owns, by the family before its first `:` (case aside).
/// Whether `source` is under a family the server files its own records under besides [`RESERVED_SOURCES`]
/// ([`ENGINE_SOURCES`]: dreams' links, conflicts' records, advice traces).
fn engine_source(source: &str) -> bool {
    source.split_once(':').is_some_and(|(f, _)| {
        let f = f.trim().to_ascii_lowercase();
        ENGINE_SOURCES.iter().any(|e| e.trim_end_matches(':') == f)
    })
}

fn reserved_source(source: &str) -> bool {
    let family = source
        .split_once(':')
        .map(|(f, _)| f.trim().to_ascii_lowercase());
    family.is_some_and(|f| {
        RESERVED_SOURCES
            .iter()
            .any(|r| r.trim_end_matches(':') == f)
    })
}

/// Whether `document` is a key under one of the server's own document prefixes (case aside), or the prefix's
/// root itself.
fn reserved_document(document: &str) -> bool {
    let d = document.trim().to_ascii_lowercase();
    RESERVED_DOCUMENTS
        .iter()
        .any(|p| d.starts_with(p) || d == p.trim_end_matches('/'))
}

/// How many scopes the background extraction works on at once (`AMPUP_MEMORY_EXTRACT_SCOPES`, default 4). Each
/// makes its own model calls in parallel, so this multiplies what is in flight at the model's API.
fn background_parallel() -> Result<usize> {
    match std::env::var("AMPUP_MEMORY_EXTRACT_SCOPES") {
        Err(_) => Ok(4),
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                anyhow::anyhow!("AMPUP_MEMORY_EXTRACT_SCOPES is a whole number above 0, not {v:?}")
            }),
    }
}

/// How long the start's warm-up may hold `/ready` at 503: `AMPUP_MEMORY_READY_TIMEOUT_SECS`, default 300 (the
/// ledger alone took two minutes cold on one deployment).
fn ready_timeout() -> Duration {
    Duration::from_secs(
        std::env::var("AMPUP_MEMORY_READY_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(300),
    )
}

/// How often the server that extracts looks in the ledger for what was just added in Studio on another server
/// ([`crate::extract::ADDED_WAKE`]).
const ADDED_POLL: Duration = Duration::from_secs(3);

/// What this server does (`AMPUP_MEMORY_ROLE`), so index builds and the rest of the background writing can run
/// apart from the servers answering reads: their memory spikes then never land beside a query.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    /// Everything (the default): serves, and does the background writing when it holds the writer lease.
    All,
    /// Serves reads and request writes; never takes the writer lease, so builds no index and writes nothing in
    /// the background. Reads use the indexes as the worker last committed them, and the rows written since.
    Serve,
    /// Takes the writer lease and does the background writing, indexing every scope in the directory that
    /// holds memory (not only those requests selected here: a worker is sent none). Warms no search index.
    Worker,
}

fn role() -> Result<Role, String> {
    match std::env::var("AMPUP_MEMORY_ROLE").as_deref() {
        Err(_) | Ok("all") => Ok(Role::All),
        Ok("serve") => Ok(Role::Serve),
        Ok("worker") => Ok(Role::Worker),
        Ok(other) => Err(format!(
            "AMPUP_MEMORY_ROLE is {other:?}: it is all (the default), serve or worker"
        )),
    }
}

/// The writer lease for this server's catalog (`writer`), or none (this server writes alone) with
/// `AMPUP_MEMORY_WRITER_LEASE=off`: for a catalog no other server shares.
fn writer_lease(role: Role) -> Arc<writer::Lease> {
    if role == Role::Serve {
        eprintln!(
            "AMPUP_MEMORY_ROLE=serve: this server never takes the writer lease; a worker does the background writing and index builds"
        );
        return writer::Lease::reader();
    }
    if std::env::var("AMPUP_MEMORY_WRITER_LEASE").is_ok_and(|v| v == "off") {
        eprintln!(
            "AMPUP_MEMORY_WRITER_LEASE=off: this server does the background writing as the only server on its catalog"
        );
        return writer::Lease::alone();
    }
    writer::Lease::kept()
}

/// What a sign-in needs, loaded: the directory, read and synced (who is disabled; this server's disabled-users
/// file's users the directory has no word about are put in it first, so every server refuses them), and the
/// served scope pinned with the ledger every scope's visibility reads. An error: not yet.
async fn warm_needed(st: &State) -> Result<()> {
    let store = st.store.read().unwrap().clone();
    if !st.fixed() {
        let f = store
            .directory()
            .await
            .context("the directory can't be read")?;
        let undecided = st.closures.undecided_in_file(&f.dir);
        if !undecided.is_empty() {
            let events: Vec<Event> = undecided
                .iter()
                .map(|u| {
                    let mut e = Event::new("memstore", "user.disable", "").user(u);
                    e.version = crate::people::directory::USERS_VERSION;
                    e
                })
                .collect();
            store
                .append_directory(&events)
                .await
                .context("put the disabled-users file's users in the directory")?;
            eprintln!(
                "disabled users: {} from AMPUP_MEMORY_DISABLED_FILE put in the directory, for every server",
                events.len()
            );
        }
        sync_closures(st).await?;
    }
    // The served scope, where it is this cell's (on an org's own cell `serve org`'s is the default cell's).
    if memstore_core::cell::holds(&st.scope) {
        store
            .pin(&st.scope, crate::MAIN)
            .await
            .with_context(|| format!("load {}", st.scope))?;
    }
    Ok(())
}

/// Load what the first reads after a start would otherwise load in a caller's request: what a sign-in needs
/// ([`warm_needed`], tried until it loads; `needed` hears when it has), then the served scope's indexes and
/// every scope in the directory whose memory was written in the last [`warm_days`] (on an org's own cell, its org
/// and teams also when someone read them in Studio lately) and not named in [`warm_skip`],
/// [`warm_concurrency`] at a time (an
/// idle one is loaded by its first read instead). A scope that fails to warm is logged and left to the
/// reads, as before.
async fn warm_up(st: Arc<State>, needed: tokio::sync::oneshot::Sender<()>) {
    let began = Instant::now();
    // The scopes this server is for (its served scope, and on an org's own cell that org and its teams) are warmed
    // first, and their recent Home readers primed before `/ready`, up to its bound: their first visits after a deploy
    // are why priming is done at all. Every other scope's priming shares one shorter deadline, and goes on in the
    // background past it.
    let served_until = tokio::time::Instant::from_std(began + ready_timeout());
    let prime_until = home_readers::prime_deadline(began, ready_timeout());
    let mut wait = Duration::from_secs(1);
    loop {
        // Not held to the background read rate: the server takes no sign-ins until it has this.
        match crate::loads::by("start", warm_needed(&st)).await {
            Ok(()) => break,
            Err(e) => {
                // Catalog and storage errors may name a signed URL: its query string stays out of the log.
                let e = writer::redacted(&e);
                eprintln!(
                    "warm-up: not ready, trying again in {}s: {e}",
                    wait.as_secs()
                );
                *st.warm_error.lock().unwrap() = Some(e);
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(30));
            }
        }
    }
    *st.warm_error.lock().unwrap() = None;
    let _ = needed.send(());
    // A worker answers no reads: its search indexes would only hold memory.
    if st.role == Role::Worker {
        return;
    }
    let store = st.store.read().unwrap().clone();
    // What `/admin` `show` (a plan's page) and a held installations list read beside the directory: two small
    // tables, read here rather than by the first of them.
    if !st.fixed() {
        if let Err(e) = store.key_usage().await {
            eprintln!("warm-up: the key usage not read (its first reader reads it): {e:#}");
        }
        if let Err(e) = store.installation_events_held().await {
            eprintln!("warm-up: the installations not read (their first reader reads them): {e:#}");
        }
    }
    let t = Instant::now();
    if cell::mine(&st.scope) {
        match search::warm(&store, &st.scope).await {
            Ok(()) => eprintln!("warmed {} in {} ms", st.scope, t.elapsed().as_millis()),
            Err(e) => eprintln!(
                "warming {} failed (reads load it): {}",
                st.scope,
                writer::redacted(&e)
            ),
        }
        warm_advice(&store, &st.scope).await;
        warm_home(&st, &store, &st.scope, false).await;
        // Its QA log decoded once before its readers' Homes read it (as every other scope's, below).
        warm_qa_log(&store, &st.scope).await;
        // Its readers primed as soon as its Home and its log are, beside the rest of its warming.
        tokio::join!(
            home_readers::prime_readers(&st, &store, &st.scope, served_until),
            warm_extractions(&store, &st.scope),
        );
    }
    if st.fixed() && !st.workspaces {
        return;
    }
    let dir = match crate::people::directory::Directory::load(&store).await {
        Ok(d) => d,
        Err(e) => {
            eprintln!("warm-up: directory unreadable, its scopes are left to reads: {e:#}");
            return;
        }
    };
    let now = crate::now_micros();
    let mut scopes = vec![];
    for (name, org) in &dir.orgs {
        let ws = crate::workspace::spec_of(&dir, name);
        if dir.purging.contains(name)
            || ws.as_ref().is_some_and(|w| w.expired(now))
            || (st.fixed() && ws.is_none())
        {
            continue;
        }
        scopes.extend(Scope::org(name));
        scopes.extend(org.teams.keys().filter_map(|t| Scope::team(name, t).ok()));
    }
    let skip = warm_skip();
    scopes.retain(|s| {
        *s != st.scope && cell::mine(s) && !s.org_name().is_some_and(|o| skipped(&skip, o))
    });
    use futures::StreamExt;
    let store = &store;
    let read_at = &st.read_at;
    let state = &*st;
    let shared_state = &st;
    // Only a scope that holds memory written lately: warming never makes tables, and an idle org's indexes would
    // hold memory no one reads (its first read loads them). Which those are, from the ledger every server reads
    // anyway, not a catalog call per org and team in the directory (a deploy restarting every server made those
    // all at once).
    let since = crate::now_micros() - warm_days() * 86_400_000_000;
    let written = match store.committed_by("", since).await {
        Ok((written, _)) => written,
        Err(e) => {
            eprintln!("warm-up: the ledger can't be read, other scopes are left to reads: {e:#}");
            return;
        }
    };
    // An org's own cell also warms its org and teams that people read in Studio lately though nothing was written
    // to them since (a team's page, its counts on the Overview): their first visits after a deploy are why their
    // readers are primed. Which those are, from each one's file of recent readers, read [`warm_concurrency`] at a
    // time: a catalog read each, only for the cell's own org and teams.
    let written = &written;
    let listed = scopes.clone();
    let scopes: Vec<Scope> = futures::stream::iter(scopes)
        .map(|s| async move {
            let warm = written.contains(&s.namespace())
                || (s.org_name().is_some_and(own_org)
                    && store
                        .recent_readers_held(&s)
                        .await
                        .is_ok_and(|r| !r.is_empty()));
            warm.then_some(s)
        })
        .buffered(warm_concurrency())
        .filter_map(futures::future::ready)
        .collect()
        .await;
    // The own org's teams warmed below for none of those reasons: served only, at the end ([`LIGHT_MOST`]).
    let light: Vec<Scope> = listed
        .into_iter()
        .filter(|s| matches!(s, Scope::Team(_)) && s.org_name().is_some_and(own_org))
        .filter(|s| !scopes.contains(s))
        .take(LIGHT_MOST)
        .collect();
    // Kept warm for a while after (`keep_warm`), as if read `warm_grace` before `keep_warm_idle` runs out.
    let kept_until = Instant::now()
        .checked_sub(keep_warm_idle().saturating_sub(warm_grace()))
        .unwrap_or_else(Instant::now);
    // An org's own cell's org and its teams first, each primed before `/ready` as the served scope is.
    let (own, others): (Vec<Scope>, Vec<Scope>) = scopes
        .into_iter()
        .partition(|s| s.org_name().is_some_and(own_org));
    let deadline = |s: &Scope| match s.org_name().is_some_and(own_org) {
        true => served_until,
        false => prime_until,
    };
    futures::stream::iter(own.into_iter().chain(others))
        .for_each_concurrent(warm_concurrency(), |scope| async move {
            let t = Instant::now();
            match search::warm(store, &scope).await {
                Ok(()) => {
                    eprintln!(
                        "warmed {scope} in {} ms ({})",
                        t.elapsed().as_millis(),
                        crate::metrics::process_memory()
                    );
                    warm_advice(store, &scope).await;
                    warm_home(state, store, &scope, true).await;
                    // The QA log loaded and decoded once before its readers are primed: their Homes' parts each read
                    // it, and four readers' parts at once waiting on its load all decoded it as it came.
                    warm_qa_log(store, &scope).await;
                    // Its readers primed as soon as its Home and its log are, beside the rest of its warming.
                    tokio::join!(
                        home_readers::prime_readers(shared_state, store, &scope, deadline(&scope)),
                        warm_extractions(store, &scope),
                    );
                    // An org's episodes, as `show` counts them for a plan's page.
                    if matches!(scope, Scope::NamedOrg(_))
                        && let Some(org) = scope.org_name()
                        && let Err(e) = count_org_episodes(store, org, false).await
                    {
                        eprintln!("warm-up: {org}'s episodes not counted (its first show counts them): {e:#}");
                    }
                    // A request's read since keeps its own, later time.
                    read_at
                        .lock()
                        .unwrap()
                        .entry(scope.clone())
                        .or_insert(kept_until);
                }
                Err(e) => eprintln!(
                    "warming {scope} failed (reads load it): {}",
                    writer::redacted(&e)
                ),
            }
        })
        .await;
    // The cell's own org's other teams (nothing written lately, no one read them in Studio lately) are served and
    // their main pinned, with its facts plan, but nothing more is loaded: a page of the org reads every team's
    // counts at once, and each team's first read after a start waited about 2 s for its tables' checks, its
    // visibility and its plan, though most such teams hold little or nothing.
    futures::stream::iter(light)
        .for_each_concurrent(warm_concurrency(), |scope| async move {
            let t = Instant::now();
            let warmed = async {
                state.serve(store, &scope).await?;
                store.pin(&scope, crate::MAIN).await?;
                store.fact_files_at(&scope).await
            };
            match warmed.await {
                Ok(_) => eprintln!(
                    "served {scope} (its main and facts plan only) in {} ms",
                    t.elapsed().as_millis()
                ),
                Err(e) => eprintln!(
                    "serving {scope} failed (reads load it): {}",
                    writer::redacted(&e)
                ),
            }
        })
        .await;
}

/// The most of the own org's teams the start serves without warming them ([`warm_up`]).
const LIGHT_MOST: usize = 32;

/// Whether `org` is one an org's own cell is for: mapped to this cell, which isn't the default one (which serves every
/// org mapped nowhere).
fn own_org(org: &str) -> bool {
    !memstore_core::cell::is_default()
        && memstore_core::cell::map()
            .get(org)
            .is_some_and(|c| c == memstore_core::cell::me())
}

/// How many scopes the start warms at once (`AMPUP_MEMORY_WARM_CONCURRENCY`, default 1): each loads every one
/// of its tables, and the servers on a catalog share its read quota, so a rolling deploy's new servers each
/// warming several scopes at once spent it beside the old servers' reads.
fn warm_concurrency() -> usize {
    std::env::var("AMPUP_MEMORY_WARM_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1usize)
        .max(1)
}

/// Orgs the start never warms (`AMPUP_MEMORY_WARM_SKIP`): comma-separated names, a trailing `*` matching any
/// name that starts with what precedes it (`e2e_*`). For orgs written often but rarely read, such as test or
/// benchmark orgs: their first read loads them instead.
fn warm_skip() -> Vec<String> {
    std::env::var("AMPUP_MEMORY_WARM_SKIP")
        .unwrap_or_default()
        .split(',')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

fn skipped(skip: &[String], org: &str) -> bool {
    skip.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => org.starts_with(prefix),
        None => org == p,
    })
}

/// How often a server touches the scopes it serves so that a read never finds them cold (`AMPUP_MEMORY_KEEP_WARM_SECS`,
/// default 20, 0 never). A scope's table plan and visibility state are kept for `AMPUP_MEMORY_MAX_STALENESS_MS` and
/// refreshed behind a read, but past `AMPUP_MEMORY_HARD_STALENESS_MS` (60 s) a read waits for them: on a busy org that
/// is a catalog walk and the unindexed files read from object storage, 30 s on one production deployment. A scope read now and then
/// went past 60 s between reads, so its next reader paid for it; touched every 20 s it never does. The scopes
/// touched are the served one, and those a request selected within [`keep_warm_idle`] (or the start's warm-up loaded,
/// within [`warm_grace`]: a new server, ready when it has warmed, is as warm for its first caller as the old one was
/// for its last), a few at a time. A touch reloads from the catalog only the tables at least half way to the hard
/// limit ([`Store::refreshing_after`]), not every table past `AMPUP_MEMORY_MAX_STALENESS_MS`: touching every scope
/// ever selected, every table each time, spent a catalog's read quota on orgs nobody read (staging, Nov 2026: 2,800
/// table loads a minute against a 3,000 limit, its test orgs among them).
/// Whether keep-warm leaves a scope's search unwarmed while the index cache is full (`AMPUP_MEMORY_KEEP_WARM_FULL_CACHE`:
/// `skip`, the default, or `run`).
fn keep_warm_skips_full_cache() -> bool {
    std::env::var("AMPUP_MEMORY_KEEP_WARM_FULL_CACHE").map_or(true, |v| v.trim() != "run")
}

fn keep_warm_every() -> Option<Duration> {
    let secs = std::env::var("AMPUP_MEMORY_KEEP_WARM_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(20);
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// How long a scope the start's warm-up loaded is kept warm when no request reads it (`AMPUP_MEMORY_WARM_GRACE_SECS`,
/// default 300): a deploy restarts every server at once, and each warmed every org written lately, most of which no
/// one reads before the next deploy.
fn warm_grace() -> Duration {
    std::env::var("AMPUP_MEMORY_WARM_GRACE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(Duration::from_secs(300), Duration::from_secs)
}

/// How long after its last read a scope is still kept warm (`AMPUP_MEMORY_KEEP_WARM_IDLE_SECS`, default 1800).
fn keep_warm_idle() -> Duration {
    std::env::var("AMPUP_MEMORY_KEEP_WARM_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(Duration::from_secs(1800), Duration::from_secs)
}

/// The tables Studio's Home reads that no search reads, so [`keep_warm`] never reloads them: the facts' rows (the
/// root's counts, the week, the dream's decisions and the proposals each read them whole) and the aggregates.
const HOME_TABLES: [&str; 2] = [crate::FACTS, crate::AGGREGATES];

/// Keeps [`HOME_TABLES`] held for a scope in use (the served one, and those [`keep_warm`] keeps) from passing the hard
/// staleness limit: every sixth of it, each one half way there or more (or held only for reuse, as the start's
/// warm-up leaves them) is reloaded, reading only the files appended since ([`Store::refresh_held`]). On its own
/// clock, not in [`keep_warm`]'s pass over its scopes, which takes seconds a scope on a large org: Home's tables went
/// unread for minutes between Home's opens, and the first open after waited for the whole facts table (3.5 s on one
/// deployment, three of Home's parts behind it). Never a table nobody read: one not held is left to its first reader.
/// About two catalog loads a minute per table and scope in use. The rest of what Home reads, a search reads too, and
/// [`keep_warm`] keeps it.
async fn keep_tables_fresh(st: Arc<State>) {
    if keep_warm_every().is_none() || st.role == Role::Worker {
        return;
    }
    loop {
        let hard = st.store.read().unwrap().hard_staleness();
        tokio::time::sleep(hard / 6).await;
        let store = st.store.read().unwrap().clone();
        let mut scopes: Vec<Scope> = vec![st.scope.clone()];
        {
            let idle = keep_warm_idle();
            let read_at = st.read_at.lock().unwrap();
            scopes.extend(
                read_at
                    .iter()
                    .filter(|(_, at)| at.elapsed() < idle)
                    .map(|(s, _)| s.clone()),
            );
        }
        scopes.sort();
        scopes.dedup();
        scopes.retain(cell::mine);
        for scope in scopes {
            // After interactive reads under way, a while at most (`crate::priority`): never holding a table's load.
            crate::priority::pause_for_reads().await;
            let t = Instant::now();
            let n = store
                .refresh_held(&scope.namespace(), &HOME_TABLES, hard / 2)
                .await;
            if t.elapsed() > Duration::from_secs(5) {
                eprintln!(
                    "keep-fresh of {scope}: {n} tables in {} ms",
                    t.elapsed().as_millis()
                );
            }
        }
    }
}

async fn keep_warm(st: Arc<State>) {
    const MOST: usize = 32;
    // How often each scope's advice lines are embedded again, for the lines learning and compiling added.
    const ADVICE_EVERY: Duration = Duration::from_secs(600);
    // A worker answers no reads, and a server that identifies no one serves one scope it already warmed.
    let Some(every) = keep_warm_every().filter(|_| st.role != Role::Worker) else {
        return;
    };
    let mut advice_at: HashMap<Scope, Instant> = HashMap::new();
    // Per scope: whether its search was last said to be left unprobed for a full index cache, and when (a change is
    // said at most once a minute, so a cache at the edge of full doesn't flip the line every round).
    let mut search_skipped: HashMap<Scope, (bool, Instant)> = HashMap::new();
    // The index cache's evictions at the last round: a full cache that evicted since is churning, and stays so while
    // it is full (a round that probed nothing evicted nothing, and isn't a reason to probe again).
    let mut evicted_at = search::index_cache_churn().map_or(0, |c| c.2);
    let mut churning = false;
    loop {
        tokio::time::sleep(every).await;
        let evicted_now = search::index_cache_churn().map_or(0, |c| c.2);
        churning = search::index_cache_full() && (churning || evicted_now > evicted_at);
        evicted_at = evicted_now;
        let store = st.store.read().unwrap().clone();
        let mut scopes: Vec<Scope> = vec![st.scope.clone()];
        {
            let idle = keep_warm_idle();
            let mut read_at = st.read_at.lock().unwrap();
            read_at.retain(|_, at| at.elapsed() < idle);
            scopes.extend(read_at.keys().cloned());
        }
        scopes.sort();
        scopes.dedup();
        scopes.retain(cell::mine);
        scopes.truncate(MOST);
        // A touch reloads only what is half way to the hard limit: what a read refreshed lately (a scope in use) is
        // left as it is, and the rest is reloaded every other touch or so, never at each one.
        let fresh_enough = store.hard_staleness() / 2;
        // The installations a held list reads, while such lists still come.
        let listed = *st.installations_listed_at.lock().unwrap();
        if listed.is_some_and(|at| at.elapsed() < keep_warm_idle())
            && let Err(e) =
                Store::refreshing_after(fresh_enough, store.installation_events_held()).await
        {
            eprintln!("keep-warm of the installations failed: {e:#}");
        }
        // What `show` reads beside the directory, while it is asked for: the keys' last uses, and the orgs' episodes.
        let shown = *st.shown_at.lock().unwrap();
        if shown.is_some_and(|at| at.elapsed() < keep_warm_idle()) {
            if let Err(e) = Store::refreshing_after(fresh_enough, store.key_usage()).await {
                eprintln!("keep-warm of the key usage failed: {e:#}");
            }
            keep_counts_fresh(&store, keep_warm_idle());
        }
        for scope in scopes {
            // Not while memory is short (`crate::running::shed`): the next round touches it.
            if crate::running::shed("keep_warm") {
                break;
            }
            // Each step waits while a Studio page or an agent's read is under way, a while at most
            // (`crate::priority`): touched a little later, never skipped.
            crate::priority::pause_for_reads().await;
            // One heavy background job at a time (`crate::priority::heavy_turn`): a touch of a large org reads its
            // passages and episode files, a GB for a few seconds.
            let _turn = crate::priority::heavy_turn().await;
            let t = Instant::now();
            // Its search's index probes and passages not while the index cache is full and evicting
            // (`AMPUP_MEMORY_KEEP_WARM_FULL_CACHE=run` probes anyway): what they would load evicts what searches hold,
            // and a busy server's warm working set larger than the cache was decoded and evicted again every round.
            // Main is still pinned, new index versions opened and the tail embedded ([`search::warm_unprobed`]).
            let skip_search = churning && keep_warm_skips_full_cache();
            let said = search_skipped.get(&scope).copied();
            if skip_search != said.is_some_and(|(s, _)| s)
                && said.is_none_or(|(_, at)| at.elapsed() >= Duration::from_secs(60))
            {
                search_skipped.insert(scope.clone(), (skip_search, Instant::now()));
                match (skip_search, search::index_cache_churn()) {
                    (true, Some((weight, capacity, evicted, _))) => eprintln!(
                        "keep-warm of {scope}: its search indexes aren't probed while the index cache is full and \
                         evicting ({} of {} MB, {evicted} entries evicted since start)",
                        weight >> 20,
                        capacity >> 20
                    ),
                    _ => eprintln!("keep-warm of {scope}: its search indexes are probed again"),
                }
            }
            let running = crate::running::running(format!("keep-warm {scope}: search"));
            let touched = async {
                if skip_search {
                    search::warm_unprobed(&store, &scope).await?;
                } else {
                    search::warm(&store, &scope).await?;
                }
                crate::priority::pause_for_reads().await;
                running.step(format!("keep-warm {scope}: qa_log"));
                crate::qa_log::warm(&store, &scope).await
            };
            match Store::refreshing_after(fresh_enough, touched).await {
                Ok(()) if t.elapsed() > Duration::from_secs(5) => {
                    eprintln!("keep-warm of {scope} took {} ms", t.elapsed().as_millis())
                }
                Ok(()) => {}
                Err(e) => eprintln!("keep-warm of {scope} failed: {}", writer::redacted(&e)),
            }
            if advice_at
                .get(&scope)
                .is_none_or(|at| at.elapsed() >= ADVICE_EVERY)
            {
                advice_at.insert(scope.clone(), Instant::now());
                crate::priority::pause_for_reads().await;
                warm_advice(&store, &scope).await;
            }
        }
    }
}

/// Keeps the directory requests are signed in by ([`Store::directory_behind`]) loaded within a third of its lag
/// while requests come through the directory here (within [`keep_warm_idle`]), so a request after a quiet spell is
/// signed in and given its scope from it, never waiting for a directory read. A load others made since (a write's
/// own, a flush's) counts: it is loaded only when no one did.
async fn keep_directory_fresh(st: Arc<State>) {
    if st.fixed() || st.role == Role::Worker {
        return;
    }
    loop {
        let store = st.store.read().unwrap().clone();
        let every = store.directory_lag() / 3;
        tokio::time::sleep(every).await;
        let in_use = {
            let idle = keep_warm_idle();
            st.read_at
                .lock()
                .unwrap()
                .values()
                .any(|at| at.elapsed() < idle)
        };
        if in_use && store.directory_age().is_some_and(|age| age >= every) {
            store.refresh_directory();
        }
    }
}

/// Embeds the lines advice routing ranks in `scope` ([`crate::advice::warm_lines`]): logged when it took a while (it
/// embedded lines) or failed. A scope with no advice has no lines.
async fn warm_advice(store: &Store, scope: &Scope) {
    let t = Instant::now();
    // A remote embedding of the lines is the scope's org's to count.
    match crate::log_org::with(scope.org_name(), crate::advice::warm_lines(store, scope)).await {
        Ok(n) if t.elapsed() > Duration::from_millis(500) => eprintln!(
            "warmed {scope}'s {n} advice lines in {} ms",
            t.elapsed().as_millis()
        ),
        Ok(_) => {}
        Err(e) => eprintln!("warming {scope}'s advice lines failed (routing embeds them): {e:#}"),
    }
}

/// Loads what Studio's Home reads of `scope` beyond what a search reads, so a server's first Home after it starts
/// reads none of it from storage: every row of the facts table (the root's counts, the dream's decisions and the
/// proposals main moved past each read it whole: its first read took 9.6 s on one deployment, with three of Home's
/// parts waiting for it), the aggregates (read with the proposals) and the bodies of the dream's records. With
/// `selected`, the scope's tables are also checked as the first request selecting it would check them
/// ([`State::serve`]). Logged when it took a while or failed; what fails is left to the reads, as before.
async fn warm_home(st: &State, store: &Store, scope: &Scope, selected: bool) {
    let t = Instant::now();
    if selected && let Err(e) = st.serve(store, scope).await {
        eprintln!(
            "warm-up: {scope}'s tables not checked (its first request checks them): {}",
            writer::redacted(&e)
        );
    }
    let ns = scope.namespace();
    let (facts, aggregates) = tokio::join!(
        store.rows(&ns, crate::FACTS),
        store.side_rows(&ns, crate::AGGREGATES)
    );
    let facts = match facts {
        Ok(f) => f.rows.iter().map(|b| b.num_rows()).sum::<usize>(),
        Err(e) => {
            eprintln!("warm-up: {scope}'s facts not read (Home's first read reads them): {e:#}");
            0
        }
    };
    if let Err(e) = aggregates {
        eprintln!("warm-up: {scope}'s aggregates not read (their first reader reads them): {e:#}");
    }
    // Loaded for the first reader to read only what was appended since, never served to it as they are.
    store.held_for_reuse(&ns, crate::FACTS);
    store.held_for_reuse(&ns, crate::AGGREGATES);
    let records = dream_review::warm(store, scope).await.unwrap_or_else(|e| {
        eprintln!(
            "warm-up: {scope}'s dream records not read (Home's first read reads them): {e:#}"
        );
        0
    });
    if t.elapsed() > Duration::from_millis(500) {
        eprintln!(
            "warmed {scope}'s Home in {} ms ({facts} fact rows, {records} dream records)",
            t.elapsed().as_millis()
        );
    }
}

/// Loads `scope`'s QA log ([`crate::qa_log::warm`]): logged when it took a while or failed.
async fn warm_qa_log(store: &Store, scope: &Scope) {
    let t = Instant::now();
    match crate::qa_log::warm(store, scope).await {
        Ok(()) if t.elapsed() > Duration::from_millis(500) => {
            eprintln!("warmed {scope}'s QA log in {} ms", t.elapsed().as_millis())
        }
        Ok(()) => {}
        Err(e) => eprintln!("warming {scope}'s QA log failed (its first read loads it): {e:#}"),
    }
}

/// Loads `scope`'s extractions table (which episodes each extractor read), which a dated search's arrivals (which
/// episodes in its window no extraction read yet, [`crate::arrivals`]) and the extractor's first round would otherwise
/// load from the catalog while they wait (4 s on a fresh server).
async fn warm_extractions(store: &Store, scope: &Scope) {
    let t = Instant::now();
    match store
        .side_rows(&scope.namespace(), crate::EXTRACTIONS)
        .await
    {
        Ok(_) if t.elapsed() > Duration::from_millis(500) => {
            eprintln!(
                "warmed {scope}'s extractions in {} ms",
                t.elapsed().as_millis()
            )
        }
        Ok(_) => {}
        Err(e) => {
            eprintln!("warming {scope}'s extractions failed (their first read loads them): {e:#}")
        }
    }
}

/// How recently a scope must have had a commit on main for the start to warm it: `AMPUP_MEMORY_WARM_DAYS`,
/// default 7. The served scope is warmed whatever its age.
fn warm_days() -> i64 {
    std::env::var("AMPUP_MEMORY_WARM_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(7)
}

/// The scopes a background loop (extraction, compiling) goes over each round. Not only those requests
/// selected since this server started (`served`, which a restart empties): every org and team in the
/// directory that holds memory, so an org nobody has selected since still gets its new episodes read.
/// Workspaces past their time to live and orgs being purged are left out. A server that identifies no one
/// takes nothing from the directory (it serves its own scope), except its live workspaces with
/// `--workspaces`. Each round starts one scope further along, so no org is always last.
///
/// Only scopes with something to go over: one nothing was ever committed to (in the ledger, which every server
/// reads anyway) is left out without a catalog read, and so is one this loop went over and found nothing left
/// to do in ([`ScopeWalk::settled`]) until it changes: a commit there, its org's or team's settings, or, for a
/// loop whose work waits on a timer, not before it has stood unchanged for that loop's `horizon`. A sign-up
/// that never writes costs the loops nothing, however many there are, and an idle org nothing once each loop
/// has been over it. Each quiet scope is looked at again anyway after a while (`recheck`, spread), in case
/// something the version doesn't show (a model back after an outage, an episode aging out of its retention) left
/// it work. A scope settles only once its version is older than the cache's hard staleness limit (and a margin):
/// a pass sooner may have read another server's tables from before the change the version shows.
struct ScopeWalk {
    round: usize,
    /// How long a scope's version must have stood before this loop may find it settled.
    horizon: Duration,
    /// How long a settled scope is left alone at most: between this and twice it, spread.
    recheck: Duration,
    /// For a loop with a horizon: how often a scope with nothing to do is gone over until then (None: every
    /// round).
    soon: Option<Duration>,
    /// How old a version must be before a pass can have read every table as of it (the cache's hard staleness
    /// limit and a margin), from the store at each round.
    floor: Duration,
    /// Each scope's version as this walk last handed it out, and since when it has had it (µs since the epoch).
    seen: HashMap<Scope, (Version, i64)>,
    /// Scopes this loop found nothing to do in: at which version, and until when they are left alone.
    quiet: HashMap<Scope, (Version, Instant)>,
}

/// What a scope's version is made of: its ledger rows (how many, the newest's time) and its settings, which say
/// what the loops do there (compiling, learning advice, models).
type Version = (u64, i64, u64);

impl Default for ScopeWalk {
    fn default() -> Self {
        ScopeWalk::waiting(Duration::ZERO)
    }
}

/// This server's search index updates, one at a time: two updating a scope's index at once undo each other's
/// work. Held by the refresh's round over the scopes, or by the maintenance window's update of a scope it rewrote.
static INDEXING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A turn at [`INDEXING`], given back when dropped (an abort at shutdown included).
struct Indexing;

impl Indexing {
    fn claim() -> Option<Indexing> {
        // Made only when the turn was free: an `Indexing` made and dropped by a claim that found it taken would
        // give back the turn its holder still has (`then_some` builds its value either way), and the next claim
        // would start a second update beside the first.
        if INDEXING.swap(true, std::sync::atomic::Ordering::AcqRel) {
            None
        } else {
            Some(Indexing)
        }
    }

    /// Wait for a turn until `deadline`; None if it didn't come.
    async fn wait(deadline: chrono::DateTime<chrono::Utc>) -> Option<Indexing> {
        loop {
            if let Some(turn) = Indexing::claim() {
                return Some(turn);
            }
            if chrono::Utc::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

impl Drop for Indexing {
    fn drop(&mut self) {
        INDEXING.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl ScopeWalk {
    /// A walk for a loop whose work in a scope can wait on a timer after its last change (a session ends idle, a
    /// dream once a day): a scope settles only once its version has stood for `horizon`.
    fn waiting(horizon: Duration) -> Self {
        ScopeWalk {
            round: 0,
            horizon,
            recheck: Duration::from_secs(6 * 3600),
            soon: None,
            floor: Duration::from_secs(180),
            seen: HashMap::new(),
            quiet: HashMap::new(),
        }
    }

    /// Settled scopes left alone for `recheck` to twice it.
    fn rechecked(mut self, recheck: Duration) -> Self {
        self.recheck = recheck;
        self
    }

    /// Until the horizon, a scope gone over with nothing to do is gone over again only every `every`.
    fn every(mut self, every: Duration) -> Self {
        self.soon = Some(every);
        self
    }

    /// This loop went over `scope` (handed out by the last [`ScopeWalk::next`]) and found nothing left to do: it
    /// is left out until its version changes, if that version has stood for the horizon.
    fn settled(&mut self, scope: &Scope) {
        let Some((version, since)) = self.seen.get(scope) else {
            return;
        };
        let stood = Duration::from_micros((crate::now_micros() - since).max(0) as u64);
        // Too soon after the change for this pass to have seen it all: once more when it can have.
        if stood < self.floor {
            self.quiet.insert(
                scope.clone(),
                (*version, Instant::now() + (self.floor - stood)),
            );
            return;
        }
        if stood < self.horizon {
            if let Some(every) = self.soon {
                self.quiet
                    .insert(scope.clone(), (*version, Instant::now() + every));
            }
            return;
        }
        let spread = Duration::from_millis(
            (uuid::Uuid::new_v4().as_u128() % (self.recheck.as_millis().max(1))) as u64,
        );
        self.quiet.insert(
            scope.clone(),
            (*version, Instant::now() + self.recheck + spread),
        );
    }

    async fn next(&mut self, state: &State, store: &Store) -> Vec<Scope> {
        self.next_keeping(state, store, &|_| false).await
    }

    /// [`ScopeWalk::next`], where `keep` says which scopes are handed out even when settled (the maintenance
    /// window's scheduled purges, which run by the clock).
    async fn next_keeping(
        &mut self,
        state: &State,
        store: &Store,
        keep: &(dyn Fn(&Scope) -> bool + Sync),
    ) -> Vec<Scope> {
        self.floor = store.hard_staleness() + Duration::from_secs(120);
        // What has been committed where, from the ledger's cached copy. Unreadable: every scope is gone over, as
        // if nothing were known.
        let versions = match store.scope_versions().await {
            Ok(v) => Some(v),
            Err(e) => {
                eprintln!("background: the ledger is unreadable, every scope is gone over: {e:#}");
                None
            }
        };
        let written = |s: &Scope| {
            versions
                .as_ref()
                .is_none_or(|v| v.contains_key(&s.namespace()))
        };
        let mut scopes = std::collections::BTreeSet::from([state.scope.clone()]);
        scopes.extend(state.served.lock().unwrap().iter().cloned());
        let mut settings: HashMap<Scope, u64> = HashMap::new();
        if !state.fixed() || state.workspaces {
            match crate::people::directory::Directory::load(store).await {
                Ok(dir) => {
                    let now = crate::now_micros();
                    let mut live = std::collections::BTreeSet::new();
                    // Held for the whole check: the loops start together, and the others then find what the
                    // first one completed instead of each asking the catalog about every scope (on BigLake that
                    // burst was answered 429).
                    let mut ready = state.walked.lock().await;
                    for (name, org) in &dir.orgs {
                        let ws = crate::workspace::spec_of(&dir, name);
                        if dir.purging.contains(name)
                            || ws.as_ref().is_some_and(|w| w.expired(now))
                            || (state.fixed() && ws.is_none())
                        {
                            continue;
                        }
                        let mut own: Vec<(Scope, u64)> = Scope::org(name)
                            .into_iter()
                            .map(|s| (s, fingerprint(&org.settings)))
                            .collect();
                        for t in org.teams.keys() {
                            own.extend(Scope::team(name, t).into_iter().map(|s| {
                                (s, fingerprint(&(&org.settings, org.team_settings.get(t))))
                            }));
                        }
                        for (scope, set) in own {
                            live.insert(scope.clone());
                            // Another cell's: never even looked at here.
                            if !cell::mine(&scope) {
                                continue;
                            }
                            // Nothing was ever committed there: nothing to go over, and no table to ask about.
                            if !written(&scope) && scope != state.scope {
                                continue;
                            }
                            settings.insert(scope.clone(), set);
                            if ready.contains(&scope) || scopes.contains(&scope) {
                                scopes.insert(scope);
                                continue;
                            }
                            // Never tables for a scope nobody has written to: only one that holds memory.
                            match store.has_episodes(&scope).await {
                                // Only ever creates missing tables: this walk never drops or deletes
                                // anything (purging is the org delete's alone).
                                Ok(true) => match store.ensure_scope(&scope).await {
                                    Ok(()) => {
                                        ready.insert(scope.clone());
                                        scopes.insert(scope);
                                    }
                                    Err(e) => eprintln!("background: {scope} skipped: {e:#}"),
                                },
                                Ok(false) => {}
                                Err(e) => eprintln!("background: {scope} skipped: {e:#}"),
                            }
                        }
                    }
                    // A scope whose org went (deleted, expired) is forgotten: a new org of the name starts over.
                    // So is a served one: selected before its org was deleted or its workspace expired.
                    ready.retain(|s| live.contains(s));
                    drop(ready);
                    scopes.retain(|s| {
                        s.org_name().is_none_or(|o| o == crate::DEFAULT_ORG) || live.contains(s)
                    });
                    scopes.insert(state.scope.clone());
                }
                // Nothing is known for sure this round: skip it, and touch nothing.
                Err(e) => {
                    eprintln!("background: directory unreadable, round skipped: {e:#}");
                    return vec![];
                }
            }
        }
        // Another cell's orgs are that cell's servers' to work on. A served scope nothing was committed to has
        // nothing to go over either.
        let mut scopes: Vec<Scope> = scopes
            .into_iter()
            .filter(|s| cell::mine(s) && (written(s) || *s == state.scope))
            .collect();
        // Each scope's version now; those this loop settled at the same version are left out until their recheck.
        // Nothing known (the ledger unreadable): every scope, and what was settled stays as it was.
        let Some(versions) = versions else {
            return self.rotated(scopes);
        };
        let now = Instant::now();
        let now_us = crate::now_micros();
        let mut handed = HashMap::new();
        let before = scopes.len();
        scopes.retain(|s| {
            let ledger = versions.get(&s.namespace()).copied().unwrap_or_default();
            let version = (
                ledger.0,
                ledger.1,
                settings.get(s).copied().unwrap_or_default(),
            );
            let since = match self.seen.get(s) {
                Some((v, at)) if *v == version => *at,
                // Only its settings changed: from now.
                Some(_) => now_us,
                // First seen (a start): since its last commit, so a restart doesn't put off every scope's
                // horizon again.
                None => ledger.1.min(now_us),
            };
            handed.insert(s.clone(), (version, since));
            let quiet = self
                .quiet
                .get(s)
                .is_some_and(|(v, until)| *v == version && now < *until);
            !quiet || keep(s)
        });
        // Forgotten once gone from the directory, or changed: a new org of a deleted one's name starts over.
        self.quiet
            .retain(|s, (v, _)| handed.get(s).is_some_and(|(now, _)| now == v));
        self.seen = handed;
        WALKS.lock().unwrap().insert(
            crate::loads::caller(),
            (scopes.len(), before - scopes.len()),
        );
        self.rotated(scopes)
    }

    /// Each round starts one scope further along, so no org is always last.
    fn rotated(&mut self, mut scopes: Vec<Scope>) -> Vec<Scope> {
        if !scopes.is_empty() {
            let n = self.round % scopes.len();
            scopes.rotate_left(n);
        }
        self.round = self.round.wrapping_add(1);
        scopes
    }
}

/// Per loop, how many scopes its last round went over and how many it left out as settled: said once a minute
/// with the catalog's loads.
static WALKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeMap<&'static str, (usize, usize)>>,
> = std::sync::LazyLock::new(Default::default);

/// [`WALKS`] as one line.
fn walks_report() -> String {
    WALKS
        .lock()
        .unwrap()
        .iter()
        .map(|(name, (over, quiet))| format!("{name} {over} ({quiet} settled)"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A short hash of what an org's (or team's) settings say, for a scope's [`Version`].
fn fingerprint(v: &impl serde::Serialize) -> u64 {
    let s = serde_json::to_string(v).unwrap_or_default();
    let d = sha2::Sha256::digest(s.as_bytes());
    u64::from_le_bytes(d[..8].try_into().unwrap_or_default())
}

/// `POST /digest/preview {person?, week?}`: a person's weekly digest as it would be mailed (`crate::digest`), sent to
/// no one. A person previews their own; another's is the org's admins' (or the operator's) to read, since it names
/// that person's sessions. On a server that identifies no one, its one caller (the operator) previews anyone's.
async fn digest_preview(
    state: &Arc<State>,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
    args: &Value,
) -> Result<Value> {
    use crate::digest::{self, Loaded, Week};
    use crate::people::directory::{Directory, Refused};
    let person = auth::norm_id(args["person"].as_str().unwrap_or(who.user()).trim());
    let week = Week::parse(args["week"].as_str().unwrap_or("last"), crate::now_micros())?;
    let store = state.store.read().unwrap().clone();
    let (org, scopes, home, reader): (Option<String>, Vec<Loaded>, Scope, Principal) = if state
        .fixed()
    {
        let loaded = Loaded::load(&store, &state.scope, None).await?;
        (
            None,
            vec![loaded],
            state.scope.clone(),
            Principal::from_parts(person.clone(), state.groups.clone()),
        )
    } else {
        let org = scope
            .org_name()
            .context("a digest is of an org: select one")?
            .to_string();
        let dir = Directory::load(&store).await?;
        if person != auth::norm_id(who.user()) && !superuser && !dir.is_admin(who.user(), via, &org)
        {
            return Err(Refused(format!(
                "{} may not read {person}'s digest (only they and {org}'s admins may)",
                who.user()
            ))
            .into());
        }
        if !dir.holds_member(&person, &org, None) {
            return Err(Refused(format!("{person} is not a member of {org}")).into());
        }
        let held = dir
            .orgs
            .get(&org)
            .map(|o| o.teams.keys().cloned().collect::<Vec<_>>());
        let mut loaded = vec![Loaded::load(&store, &Scope::org(&org)?, None).await?];
        for t in held.unwrap_or_default() {
            let s = Scope::team(&org, &t)?;
            if dir.holds_member(&person, &org, Some(&t)) && store.has_episodes(&s).await? {
                loaded.push(Loaded::load(&store, &s, Some(t)).await?);
            }
        }
        let mut groups = state.closures.apply(&person, vec![]);
        let all = auth::acl::org_wide(&org);
        if !groups.contains(&all) {
            groups.push(all);
        }
        let home = Scope::org(&org)?;
        (
            Some(org),
            loaded,
            home,
            Principal::from_parts(person.clone(), groups),
        )
    };
    let unsubscribe = match (
        state.secret_key.as_ref(),
        std::env::var("AMPUP_MEMORY_PUBLIC_URL"),
    ) {
        (Some(k), Ok(base)) if !base.trim().is_empty() => {
            Some(digest::unsubscribe_link(k, &base, org.as_deref(), &person))
        }
        _ => None,
    };
    let p = digest::preview_in(
        &store,
        org.as_deref(),
        &scopes,
        &home,
        &reader,
        week,
        unsubscribe,
    )
    .await?;
    Ok(p.json())
}

/// Gives up the sends left unsent past their retries in every org this server serves (or its own scope, on a server
/// that identifies no one), where they are kept: each org's own scope ([`crate::digest::give_up_overdue`]).
async fn digest_give_up(
    state: &Arc<State>,
    store: &Store,
    walk: &mut ScopeWalk,
    now: i64,
) -> Result<()> {
    let mut homes = vec![];
    if state.fixed() {
        homes.push(state.scope.clone());
    } else {
        // The orgs a round sends for (`digest_round`): those the directory holds, whatever their setting now.
        let dir = crate::people::directory::Directory::load(store).await?;
        let mut orgs: std::collections::BTreeSet<String> = Default::default();
        for s in walk.next(state, store).await {
            if let Some(o) = s.org_name().filter(|o| dir.orgs.contains_key(*o)) {
                orgs.insert(o.to_string());
            }
        }
        for o in orgs {
            homes.push(Scope::org(&o)?);
        }
    }
    let mut failed = 0;
    for home in homes {
        if !state.writer.holds() {
            anyhow::bail!("the writer lease moved: the next holder gives up the rest");
        }
        match crate::digest::give_up_overdue(store, &home, now).await {
            Ok(0) => {}
            Ok(n) => eprintln!("digest {home}: {n} sends past their retries given up"),
            Err(e) => {
                eprintln!("digest {home}: sends past their retries not given up: {e:#}");
                failed += 1;
            }
        }
    }
    anyhow::ensure!(
        failed == 0,
        "{failed} orgs' sends weren't gone over: tried again"
    );
    Ok(())
}

/// One round of the weekly digest of `week`: every org this server serves (or its own scope, on a server that
/// identifies no one), each org whose round completed already in this process skipped (`done`); what was sent is
/// recorded in the store, so a restart or another holder sends nothing twice.
async fn digest_round(
    state: &Arc<State>,
    store: &Store,
    sender: &crate::digest::Sender,
    week: crate::digest::Week,
    walk: &mut ScopeWalk,
    done: &mut std::collections::BTreeSet<(Option<String>, crate::digest::Week)>,
) -> Result<()> {
    use crate::digest::{self, Loaded};
    let holds = || state.writer.holds();
    let mut orgs: Vec<digest::Org> = vec![];
    if state.fixed() {
        if done.contains(&(None, week)) {
            return Ok(());
        }
        let loaded = Loaded::load(store, &state.scope, None).await?;
        let people = digest::askers(loaded.log(), week)
            .into_iter()
            .map(|p| (p, vec![0]))
            .collect();
        orgs.push(digest::Org {
            org: None,
            home: state.scope.clone(),
            scopes: vec![loaded],
            people,
        });
    } else {
        let dir = crate::people::directory::Directory::load(store).await?;
        let mut by_org: std::collections::BTreeMap<String, Vec<Scope>> = Default::default();
        for s in walk.next(state, store).await {
            if let Some(o) = s.org_name() {
                by_org.entry(o.to_string()).or_default().push(s.clone());
            }
        }
        for (org, scopes) in by_org {
            if !dir.orgs.contains_key(&org)
                || !dir.digest(&org)
                || done.contains(&(Some(org.clone()), week))
            {
                continue;
            }
            let mut loaded = vec![];
            for s in &scopes {
                loaded.push(Loaded::load(store, s, digest::team_of(s)).await?);
            }
            let people = digest::members(&dir, &org)
                .into_iter()
                .map(|p| {
                    let r = digest::readable(&dir, &org, &p, &loaded);
                    (p, r)
                })
                .filter(|(_, r)| !r.is_empty())
                .collect();
            orgs.push(digest::Org {
                org: Some(org.clone()),
                home: Scope::org(&org)?,
                scopes: loaded,
                people,
            });
        }
    }
    for org in orgs {
        let name = org.org.clone();
        let reader = |person: &str| {
            let person = auth::norm_id(person);
            let groups = match &name {
                Some(o) => {
                    let mut g = state.closures.apply(&person, vec![]);
                    let all = auth::acl::org_wide(o);
                    if !g.contains(&all) {
                        g.push(all);
                    }
                    g
                }
                None => state.groups.clone(),
            };
            Principal::from_parts(person, groups)
        };
        let r = digest::send_org(store, sender, &org, week, &reader, &holds).await?;
        if r.sent + r.failed + r.given_up > 0 {
            eprintln!(
                "digest {} {}: {} sent, {} failed, {} given up, {} already sent, {} inactive, {} unsubscribed",
                org.home,
                week.label(),
                r.sent,
                r.failed,
                r.given_up,
                r.already,
                r.inactive,
                r.unsubscribed
            );
        }
        if r.failed == 0 {
            done.insert((name, week));
        }
    }
    Ok(())
}

/// The scope the operator's admin key ingests into: the org (or its team) it selects, if the directory
/// holds it (and, for a workspace, while it lives); else the served scope.
async fn operator_ingest_scope(
    state: &State,
    org: Option<&str>,
    team: Option<&str>,
) -> Result<Scope> {
    let bad = |m: String| -> anyhow::Error { BadRequest(m).into() };
    let Some(org) = org else {
        return match team {
            None => Ok(state.scope.clone()),
            Some(_) => Err(bad("select the team's org too (x-memstore-org)".into())),
        };
    };
    let store = state.store.read().unwrap().clone();
    let dir = crate::people::directory::Directory::load(&store).await?;
    let Some(o) = dir.orgs.get(org) else {
        return Err(bad(format!("no org {org} in the directory")));
    };
    if let Some(ws) = crate::workspace::spec_of(&dir, org)
        && ws.expired(crate::now_micros())
    {
        return Err(bad(format!("workspace {org} is past its time to live")));
    }
    let scope = match team {
        None => Scope::org(org),
        Some(t) if o.teams.contains_key(t) => Scope::team(org, t),
        Some(t) => return Err(bad(format!("no team {t} in org {org}"))),
    }
    .map_err(|e| bad(format!("{e:#}")))?;
    state.serve(&store, &scope).await?;
    state.read(&scope);
    Ok(scope)
}

/// The scope the operator's `/retract` or `/acl` acts in: the org or team it selects, else the served scope; on
/// main as it is now.
async fn retract_scope(
    state: &State,
    view: &View,
    query: &str,
    org: &Option<String>,
    team: &Option<String>,
) -> Result<Scope> {
    if !view.is_main() || named_scope(query).is_some() {
        return Err(BadRequest(
            "this acts on main as it is now, in the org or team selected (x-memstore-org, x-memstore-team): drop the branch, snapshot and scope".into(),
        )
        .into());
    }
    operator_ingest_scope(state, org.as_deref(), team.as_deref()).await
}

/// What `/retract` (and `/acl`'s scope) answers for an outcome.
fn retract_reply(done: Result<Value>) -> (StatusCode, Value) {
    match done {
        Ok(v) => (StatusCode::OK, v),
        Err(e) => {
            if let Some(b) = e.downcast_ref::<BadRequest>() {
                return (StatusCode::BAD_REQUEST, json!({"error": b.0}));
            }
            if let Some(f) = e.downcast_ref::<Forbidden>() {
                return (StatusCode::FORBIDDEN, json!({"error": f.0}));
            }
            // Details stay in the log; the connector retries a 5xx.
            eprintln!("retract failed: {e:#}");
            crate::report::failure("retract", &e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "retract failed"}),
            )
        }
    }
}

/// What `/ingest` answers for a batch's outcome.
fn ingest_reply(done: Result<Value>) -> (StatusCode, Value) {
    match done {
        Ok(v) => (StatusCode::OK, v),
        // Not retried: a connector that resends gets the same answer until the cap moves.
        Err(ref e) if let Some(l) = crate::limits::LimitReached::of(e) => {
            (limit_status(l), l.body())
        }
        Err(ref e) if let Some(c) = e.downcast_ref::<crate::workspace::CapReached>() => (
            StatusCode::FORBIDDEN,
            json!({"error": c.0, "cap_reached": true}),
        ),
        Err(ref e) if let Some(f) = e.downcast_ref::<Forbidden>() => {
            (StatusCode::FORBIDDEN, json!({"error": f.0}))
        }
        // Widening who reads an episode that facts on owned entities cite waits for those owners: not retried,
        // as the same batch gets the same answer until they approve.
        Err(ref e) if crate::governance::OwnerApprovalRequired::caused(e) => (
            StatusCode::CONFLICT,
            json!({"error": format!("{e:#}"), "owner_approval_required": true}),
        ),
        Err(e) => match e.downcast_ref::<BadRequest>() {
            Some(b) => (StatusCode::BAD_REQUEST, json!({"error": b.0})),
            None => {
                // Details stay in the log; the connector retries a 5xx (a throttled catalog's 503 after its wait).
                eprintln!("ingest failed: {e:#}");
                crate::report::failure("ingest", &e);
                match memstore_core::retry::is_throttled(&e) {
                    true => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"error": "the catalog is busy: try again shortly",
                               "retry_after_secs": memstore_core::wait_hint(&e).as_secs().max(1)}),
                    ),
                    false => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "ingest failed"}),
                    ),
                }
            }
        },
    }
}

/// `/closure` (public port, an admin API key): the customer's systems push a membership change (a
/// Slack join or leave, a team move). It lands on that caller's next request: no token re-minting, no
/// re-indexing. Body: `{"user": "...", "add": [...], "remove": [...]}`; both lists empty clears it.
/// `POST /team` (admin API key): the pilot team csv, replacing the one pushed before. Body: the csv text. Kept
/// in the directory (`team.csv`), so every server on the catalog takes it; every person's closure follows on
/// their next request. Where a server has its own csv too (`AMPUP_MEMORY_TEAM_CSV`), only the people both list hold
/// team groups, the pushed csv's (`auth::acl::team_of`): taking a leaver out of either is enough. Answers
/// `{"people": n}`; a csv that doesn't parse changes nothing and says why. `DELETE /team` clears the pushed
/// csv (each server goes back to its own, if any).
async fn set_team(state: &State, token: Option<&str>, body: &[u8], clear: bool) -> Result<Value> {
    let actor = require_admin(state, token).await?;
    let (e, n) = if clear {
        (Event::new(&actor, "team.csv", ""), 0)
    } else {
        let text =
            std::str::from_utf8(body).map_err(|_| BadRequest("the csv must be utf-8".into()))?;
        let team = team::Team::parse(text).map_err(|e| BadRequest(format!("{e:#}")))?;
        (
            Event::new(&actor, "team.csv", "").detail(text),
            team.people().len(),
        )
    };
    let mut e = e;
    e.version = crate::people::directory::USERS_VERSION;
    // In the directory first, for every server; in force here once this server has read it back.
    let store = state.store.read().unwrap().clone();
    store.append_directory(&[e]).await?;
    sync_closures(state).await?;
    let mut v = if clear {
        json!({"cleared": true})
    } else {
        json!({"people": n})
    };
    if state.team_file {
        v["note"] = json!(
            "this server has its own team csv (AMPUP_MEMORY_TEAM_CSV) too: only people both csvs list hold team groups"
        );
    }
    Ok(v)
}

async fn set_closure(state: &State, token: Option<&str>, body: &[u8]) -> Result<Value> {
    let admin = require_admin(state, token).await?;
    let req: Value = serde_json::from_slice(body)?;
    let user = req["user"].as_str().unwrap_or_default();
    anyhow::ensure!(!user.is_empty(), "user is required");
    let list = |k: &str| -> Result<Vec<String>> {
        req[k]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|g| {
                        g.as_str()
                            .filter(|g| !g.is_empty() && !g.contains(','))
                            .map(String::from)
                            .ok_or_else(|| anyhow::anyhow!("{k} entries are non-empty strings"))
                    })
                    .collect()
            })
            .unwrap_or_else(|| Ok(vec![]))
    };
    let (add, remove) = (list("add")?, list("remove")?);
    // `"disabled": true` refuses every request as this user from now on (a deprovisioned account); `false`
    // lets them back in. A request that only sets it leaves the user's group edits alone.
    let disabled = match req.get("disabled") {
        None => None,
        Some(d) => Some(
            d.as_bool()
                .ok_or_else(|| anyhow::anyhow!("disabled is true or false"))?,
        ),
    };
    if let Some(disabled) = disabled {
        anyhow::ensure!(
            !(disabled && auth::acl::disabled_id(&admin) == auth::acl::disabled_id(user)),
            "an admin key can't disable its own user"
        );
    }
    let edits = disabled.is_none() || req.get("add").is_some() || req.get("remove").is_some();
    // The directory first, so every server takes the change (each reads it before signing anyone in); a
    // change it doesn't hold is made nowhere.
    let mut events = vec![];
    if let Some(d) = disabled {
        let mut e =
            Event::new(&admin, if d { "user.disable" } else { "user.enable" }, "").user(user);
        if d {
            e.version = crate::people::directory::USERS_VERSION;
        }
        events.push(e);
    }
    if edits {
        let edit = crate::people::directory::ClosureEdit { add, remove };
        let mut e = Event::new(&admin, "closure.set", "")
            .user(user)
            .detail(&serde_json::to_string(&edit)?);
        e.version = crate::people::directory::USERS_VERSION;
        events.push(e);
    }
    let store = state.store.read().unwrap().clone();
    store.append_directory(&events).await?;
    if let Some(disabled) = disabled {
        // This server's own file too, if it keeps one.
        state.closures.set_disabled(user, disabled)?;
    }
    // In force here once this server has read the directory back (as every other server does): the
    // directory, not this server's memory, is what decides.
    sync_closures(state).await?;
    Ok(json!({"ok": true}))
}

/// Take the deployment-wide access state (disabled users, closure edits, the team csv) from the directory as
/// of now (at most `AMPUP_MEMORY_MAX_STALENESS_MS` behind other servers): before any sign-in decision, so a user
/// disabled through another server is refused here too. Fails closed: an unreadable directory signs no one in,
/// and nor does one this engine stops folding short of, at a change of a newer version (a newer engine wrote
/// it; it may disable someone, and this engine can't tell).
async fn sync_closures(state: &State) -> Result<()> {
    if state.fixed() {
        return Ok(());
    }
    let store = state.store.read().unwrap().clone();
    let f = store
        .directory_behind()
        .await
        .context("the directory (who is disabled) can't be read")?;
    if let Some((version, _)) = f.blocked {
        anyhow::bail!(
            "the directory holds {}: no one is signed in until a newer engine serves",
            crate::people::directory::blocked_why(version)
        );
    }
    state.closures.sync(f.events, &f.digest, &f.dir)
}

async fn refresh(state: &Arc<State>) -> Result<()> {
    if state.google().is_some() {
        let (ok, urls) = platform::cloud_run_verifies_callers()
            .await
            .unwrap_or_else(|e| {
                eprintln!(
                    "can't confirm Cloud Run IAM verifies callers (refusing stripped tokens): {e:#}"
                );
                (false, vec![])
            });
        if !urls.is_empty() {
            *state.service_urls.write().unwrap() = urls;
        }
        state
            .cloud_run_verifies
            .store(ok, std::sync::atomic::Ordering::Relaxed);
        let unknown = matches!(
            state.google(),
            Some(Identity::Google { bigquery: None, .. })
        ) && state.learned_bigquery.read().unwrap().is_none();
        if let (true, true, Some(f)) = (ok, unknown, whoami_function()) {
            // BigQuery calls /whoami as its service agent, with the nonce; the handler collects who presented it.
            let nonce = uuid::Uuid::new_v4().to_string();
            *state.learning.lock().unwrap() = Some((nonce.clone(), vec![]));
            let sql = format!("SELECT `{f}`(@nonce)");
            let ran = platform::bigquery_dml(&sql, &[("nonce", "STRING", json!(nonce))]).await;
            let (_, subs) = state.learning.lock().unwrap().take().unwrap_or_default();
            match (ran, subs.as_slice()) {
                (Ok(()), [sub]) => {
                    eprintln!("learned BigQuery's caller id {sub}");
                    *state.learned_bigquery.write().unwrap() = Some(sub.clone());
                }
                (Ok(()), _) => eprintln!(
                    "whoami: {} callers presented the nonce; not learning (SQL callers refused)",
                    subs.len()
                ),
                (Err(e), _) => {
                    eprintln!("can't learn BigQuery's caller id yet (SQL callers refused): {e:#}")
                }
            }
        }
    }
    // A fresh catalog (and with it fresh catalog and storage tokens, which expire after about an
    // hour) goes in at once, every refresh. It reads through the previous store's caches, so searches
    // don't all go back to the catalog when it does; cached tables are reloaded through the fresh
    // catalog as they age past the staleness window. The index update follows in the background, one
    // at a time: a long first build must not hold back the credentials.
    let previous = state.store.read().unwrap().clone();
    let store = Arc::new(
        Store::new(match &state.catalog {
            Some(c) => c.clone(),
            None => platform::catalog_from_env().await?,
        })
        .sharing_directory(&previous)
        .sharing_caches(&previous)
        // The index stays where serving started it (`Options::index_base`), not the default location.
        .with_index_base(previous.index_base())
        .with_chunking(previous.chunking().0, previous.chunking().1),
    );
    *state.store.write().unwrap() = store.clone();
    // Reloading every cached table only matters when a cached copy can outlive a refresh: with the hard staleness
    // limit shorter than the refresh, a read past it reloads through this catalog anyway, and a reload of every
    // table of every org at each refresh spent read quota on tables no one asked for again.
    // Not while memory is short (`crate::running::shed`): a reload holds a table's old copy and its new one at once,
    // and a read past the hard limit reloads what it reads anyway.
    if store.hard_staleness() >= catalog_refresh() && !crate::running::shed("rewarm") {
        let rewarm = store.clone();
        tokio::spawn(crate::loads::by(
            "rewarm",
            async move { rewarm.rewarm().await },
        ));
    }
    // A worker's walk over the directory, kept across rounds (it remembers the scopes whose tables it has
    // completed).
    static WALK: std::sync::LazyLock<tokio::sync::Mutex<ScopeWalk>> =
        std::sync::LazyLock::new(Default::default);
    // Only the server that holds the writer lease updates the index: two updating it at once undo each
    // other's work (`writer`). The others read what it writes.
    if state.writer.holds()
        && let Some(turn) = Indexing::claim()
    {
        let mut scopes = vec![state.scope.clone()];
        scopes.extend(state.served.lock().unwrap().iter().cloned());
        scopes.dedup();
        scopes.retain(cell::mine);
        let (index_ok, metrics) = (state.index_ok.clone(), state.metrics.clone());
        let store = state.writing_store();
        let lease = state.writer.clone();
        let st = state.clone();
        state.background("index", async move {
            // Requests select the scopes a serving server indexes; a worker is sent none, so it indexes every
            // scope in the directory that holds memory.
            if st.role == Role::Worker {
                scopes = WALK.lock().await.next(&st, &store).await;
            }
            let started = std::time::Instant::now();
            let mut all = true;
            let went = !scopes.is_empty();
            for scope in scopes {
                if !lease.holds() {
                    all = false;
                    break;
                }
                let r = crate::log_org::with(scope.org_name(), async {
                    let turn = writer::Turn::acquire(
                        &store,
                        &format!("index:{scope}"),
                        chrono::Utc::now() + chrono::Duration::seconds(30),
                    )
                    .await?;
                    let indexed = turn.store(&store);
                    let result = async {
                        search::update(&indexed, &scope).await?;
                        crate::search::passages::update(&indexed, &scope).await
                    }
                    .await;
                    turn.finish(&indexed).await;
                    result
                })
                .await;
                match r {
                    // Up to date with what it holds: nothing to index until something is committed there.
                    // (Unless a first build of the deduplicated passage layout stopped at its budget: more to do.)
                    Ok(_)
                        if st.role == Role::Worker
                            && !crate::search::passages::v2::unfinished(&scope) =>
                    {
                        WALK.lock().await.settled(&scope)
                    }
                    Ok(_) => {}
                    Err(e) => {
                        all = false;
                        metrics.index_failures.inc();
                        eprintln!(
                            "index update of {scope} failed (search keeps the previous index): {e:#}"
                        );
                    }
                }
            }
            if all {
                *index_ok.lock().unwrap() = Some(started);
            }
            // A worker answers no searches, so what its round loaded into the index and metadata caches (largely the
            // segments and versions the round itself replaced) is let go once the round is done; the next round
            // loads what it needs. Only a round that went over a scope: one with nothing to do loaded nothing.
            if st.role == Role::Worker && went {
                let held = search::clear_lance_caches().await;
                if held >= 1 << 20 {
                    eprintln!(
                        "index round done: let go of {} MB of index and metadata caches (a worker serves no searches)",
                        held >> 20
                    );
                }
            }
            drop(turn);
        });
    }
    Ok(())
}

async fn handle(
    state: Arc<State>,
    req: Request<Incoming>,
    internal: bool,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let reply = |code, body: Value| {
        Response::builder()
            .status(code)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap()
    };
    // A request the keyed port let in ([`keyed_gate`]): whether its key only reads. Its key is the guard there, and
    // its `Host` the front proxy's, so the loopback-name check below is this machine's other port's alone.
    let keyed_caller = req.extensions().get::<KeyedCaller>().cloned();
    let keyed = keyed_caller
        .as_ref()
        .map(|k| k.role == crate::people::directory::KeyRole::Reader);
    if state.loopback_only && keyed.is_none() && !addressed_to_this_machine(req.headers()) {
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({"error": "this server answers requests to 127.0.0.1 or localhost only"}),
        ));
    }
    let path = req.uri().path().to_string();
    // `/mcp/hook` is `/mcp` for memstore's own hook client, an address no MCP host is configured with, so a model
    // never reaches it: only there does get_advice take the arguments that keep or record what it carries.
    let hook = path == "/mcp/hook";
    let path = if hook { "/mcp".to_string() } else { path };
    // The readiness probe, without credentials and saying nothing about anyone's memory: the start's warm-up
    // is done (or gave up at its bound), so a caller sent here doesn't pay for it. A rolling deploy waits
    // for it before moving traffic. (Liveness is any other unknown GET, `/health` or `/healthz`: `{"ok": true}`
    // as soon as the port is bound.)
    if !internal && path == "/ready" {
        let ready = state.ready.load(std::sync::atomic::Ordering::Acquire);
        let stopping = state.stopping.load(std::sync::atomic::Ordering::Acquire);
        let unplaceable = state.writer.unplaceable();
        let mut v = state.writer.status();
        // A directory this engine stops folding short of signs no one in: traffic belongs on a server that
        // reads it (a rolling deploy's newer one), and an operator must see it.
        let blocked = state
            .store
            .read()
            .unwrap()
            .directory_metrics()
            .blocked
            .get()
            != 0;
        v["ready"] = json!(ready && !stopping && unplaceable.is_none() && !blocked);
        if blocked {
            v["directory_blocked"] = json!(true);
        }
        if stopping {
            v["stopping"] = json!(true);
        } else if !ready {
            v["warming_secs"] = json!(state.started.elapsed().as_secs());
            // The details are in the log: this probe answers without credentials.
            if state.warm_error.lock().unwrap().is_some() {
                v["error"] = json!(
                    "the directory or the served scope failed to load: retrying (the log says why)"
                );
            }
        }
        let code = if v["ready"] == true {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        return Ok(reply(code, v));
    }
    let req_query = req.uri().query().unwrap_or_default().to_string();
    let base = state.public_url.clone();
    // MCP authorization discovery (RFC 9728): where clients, `memstore auth login` among them, sign in.
    let (sel_org, sel_team) = selection(&req);
    let view = View::of(&req);
    if path.starts_with("/.well-known/oauth-protected-resource") {
        return Ok(
            match protected_resource(&state, &base, sel_org.as_deref()).await {
                Some(v) => reply(StatusCode::OK, v),
                None => reply(
                    StatusCode::NOT_FOUND,
                    json!({"error": "no sign-in configured"}),
                ),
            },
        );
    }
    // A refusal tells an MCP client where to sign in: the selected org's provider, if it has one.
    let sign_in_here = state.token_auth().is_some();
    let unauthorized = |msg: &str| {
        let mut r = reply(StatusCode::UNAUTHORIZED, json!({"error": msg}));
        if sign_in_here {
            let org = sel_org
                .as_deref()
                .filter(|o| crate::check_name("org", o).is_ok())
                .map(|o| format!("?org={o}"))
                .unwrap_or_default();
            let v = format!(
                "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource{org}\""
            );
            r.headers_mut()
                .insert(hyper::header::WWW_AUTHENTICATE, v.parse().unwrap());
        }
        r
    };
    // Every 401 and 403 goes to the audit log: the caller (`-`: no credential proved who), the route (never
    // the caller's text), the status and a reason code. An org's only when the caller belongs to it.
    let route = audit::route(&path);
    // The org provider that signed the caller in, once known (`refusal_voucher`).
    let voucher = std::sync::OnceLock::<String>::new();
    let refused = |org: Option<(String, i64)>, actor: &str, status: u16, why: audit::Reason| {
        state
            .metrics
            .refusals
            .with_label_values(&[why.code()])
            .inc();
        let org = org.as_ref().map(|(o, i)| (o.as_str(), *i));
        let by = voucher.get().map(String::as_str);
        state.audit.refusal_via(org, actor, by, route, status, why)
    };
    // DNS-rebinding guard (MCP spec): browsers send Origin, MCP clients and Snowflake/BigQuery
    // don't. Refuse any Origin that isn't explicitly allowed.
    if let Some(origin) = req
        .headers()
        .get(hyper::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        // A local server's own port (`serve --local`, not its keyed port) answers its caller as the org's admin,
        // with no credential: of browser pages only the one it served itself (Studio) reaches it, whatever
        // AMPUP_MEMORY_ALLOWED_ORIGINS says. That list is for pages and extensions that bring a credential: a
        // keyed port's key, or a sign-in.
        let own_port = state.loopback_only && keyed.is_none();
        let allowed = match own_port {
            true => String::new(),
            false => std::env::var("AMPUP_MEMORY_ALLOWED_ORIGINS").unwrap_or_default(),
        };
        // A page this local server served itself (Studio): its origin is exactly the address the request was sent
        // to, a loopback one (`addressed_to_this_machine` above). A page of any other origin, another port on
        // this machine included, sends its own `Origin`, which no page can set.
        let same_origin = own_port
            && req
                .headers()
                .get(hyper::header::HOST)
                .and_then(|h| h.to_str().ok())
                .is_some_and(|h| origin == format!("http://{h}"));
        if !same_origin
            && !allowed
                .split(',')
                .any(|a| !a.is_empty() && a.trim() == origin)
        {
            refused(None, "-", 403, audit::Reason::Origin);
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": "origin not allowed"}),
            ));
        }
    }
    // `x-memstore-as`: the member a recorder key acts for ([`act_as`]), on the runs, advice and sessions routes
    // only. Anywhere else it is refused, never ignored, before anything else is done. Unreadable (not UTF-8)
    // reads as empty, which is refused once the caller is known.
    let acting_as: Option<String> = req
        .headers()
        .get(AS_HEADER)
        .map(|v| v.to_str().map(|s| s.trim().to_string()).unwrap_or_default());
    if acting_as.is_some()
        && (internal
            || !matches!(
                path.as_str(),
                "/runs"
                    | "/runs/reward"
                    | "/advice"
                    | "/sessions"
                    | "/sessions/end"
                    | "/sessions/prs"
                    | "/mcp"
            ))
    {
        refused(None, "-", 403, audit::Reason::AsDenied);
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({"error": "x-memstore-as is taken on /runs, /runs/reward, /advice, /sessions, /sessions/end, /sessions/prs and /mcp only"}),
        ));
    }
    // A platform key's tenant and user (`tenants`): ids as sent, attributes percent-encoded. Checked here, used
    // once the caller is known to be a platform key, and refused from anyone else.
    let tenant_headers = match tenants::Headers::of(req.headers()) {
        Ok(h) => h,
        Err(e) => return Ok(reply(StatusCode::BAD_REQUEST, json!({"error": e}))),
    };
    let method = req.method().clone();
    if path == "/mcp" && req.method() != hyper::Method::POST {
        // Stateless server: no server-initiated stream to open.
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST JSON-RPC to /mcp"}),
        ));
    }
    // Setup asks this once, through a BigQuery remote function, to learn the subject id of BigQuery's service
    // agent (AMPUP_MEMORY_BIGQUERY_CALLER). It only tells a caller who it is.
    if path == "/whoami" && state.google().is_some() {
        let token = req
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| {
                v.to_str()
                    .ok()?
                    .split_once(' ')
                    .map(|(_, t)| t.trim().to_string())
            });
        let trust = state
            .cloud_run_verifies
            .load(std::sync::atomic::Ordering::Relaxed);
        let audiences = state.audiences();
        let body = http_body_util::Limited::new(req.into_body(), 64 << 10)
            .collect()
            .await
            .map(|b| b.to_bytes())
            .unwrap_or_default();
        let calls = serde_json::from_slice::<Value>(&body).unwrap_or_default()["calls"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let who = match token {
            Some(t) => platform::google_caller(&t, trust, &audiences).await,
            None => Err(anyhow::anyhow!("no token")),
        };
        return Ok(match who {
            Ok((email, sub)) => {
                if let Some((nonce, subs)) = state.learning.lock().unwrap().as_mut()
                    && email.is_none()
                    && calls.iter().any(|c| c[0].as_str() == Some(nonce.as_str()))
                    && !subs.contains(&sub)
                {
                    subs.push(sub.clone());
                }
                let n = calls.len().max(1);
                reply(StatusCode::OK, json!({"replies": vec![sub; n]}))
            }
            Err(e) => {
                eprintln!("whoami refused: {e:#}");
                reply(StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}))
            }
        });
    }
    if !internal && path == "/metrics" {
        let (_, token, _) = state.pick(req.headers());
        return Ok(match require_admin(&state, token.as_deref()).await {
            Ok(_) => metrics_reply(&state),
            Err(e) => {
                eprintln!("metrics refused: {e:#}");
                let why = match token {
                    None => audit::Reason::NoCredential,
                    Some(_) => audit::Reason::of_401(&e.to_string()),
                };
                refused(None, "-", 401, why);
                reply(StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}))
            }
        });
    }
    if !internal && path == "/telemetry" && req.method() == hyper::Method::GET {
        let (_, token, _) = state.pick(req.headers());
        return Ok(match require_admin(&state, token.as_deref()).await {
            Ok(_) => match async {
                let usage = crate::telemetry::Envelope {
                    contract: crate::telemetry::CONTRACT,
                    deployment: crate::telemetry::DeploymentId::from_env()?,
                    sent_at: chrono::Utc::now(),
                    payload: crate::telemetry::Payload::Usage(
                        crate::usage::METER.current(chrono::Utc::now()),
                    ),
                };
                Ok::<_, anyhow::Error>([
                    telemetry_state(&state)?,
                    latest_inventory(&state).await?,
                    usage,
                    telemetry_advice(&state).await?,
                ])
            }
            .await
            {
                Ok(e) => reply(
                    StatusCode::OK,
                    json!({"would_send": e, "limits": *state.limits.read().unwrap()}),
                ),
                Err(e) => reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": format!("{e:#}")}),
                ),
            },
            Err(e) => {
                eprintln!("telemetry refused: {e:#}");
                let why = match token {
                    None => audit::Reason::NoCredential,
                    Some(_) => audit::Reason::of_401(&e.to_string()),
                };
                refused(None, "-", 401, why);
                reply(StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}))
            }
        });
    }
    let acl_roles = internal && path == "/acl_roles";
    let closure = !internal && path == "/closure";
    let acl_feed = !internal && path == "/acl";
    let me = !internal && path == "/me";
    let doctor = !internal && path == "/doctor";
    let admin = !internal && path == "/admin";
    let team_csv = !internal && path == "/team";
    let team_clear = team_csv && req.method() == hyper::Method::DELETE;
    let installations = !internal && path == "/installations";
    let ingest = !internal && path == "/ingest";
    let remember_route = !internal && path == "/remember";
    // The Studio's "Add to memory" (`learn`): files and text added by hand, and what was learned from them.
    let learn_route = !internal && path == "/learn";
    let learn_status = !internal && path == "/learn/status";
    // A connected repository's own skills: how the sessions that loaded them went, and revisions proposed from that.
    let skill_review_route = !internal && path == "/skills/review";
    // The filterable lists are `/browse` ops with a path of their own: its scope selection, ACLs and metering.
    let list_op = match path.as_str() {
        "/facts/list" => Some("facts"),
        "/advice/list" => Some("advice"),
        "/lessons" => Some("lessons"),
        _ => None,
    };
    let browse = !internal && (path == "/browse" || list_op.is_some());
    let agent_route = !internal && path == "/agent/run";
    let index_notes_route = !internal && path == "/index/notes";
    if index_notes_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {items, model?} to /index/notes"}),
        ));
    }
    // A platform's tenants (`tenants`): a platform key's alone.
    let tenants_route = !internal && (path == "/tenants" || path.starts_with("/tenants/"));
    if agent_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {question, tools, model?, max_tool_calls?} to /agent/run"}),
        ));
    }
    if browse && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {op, path} to /browse, or {filters} to /facts/list, /advice/list or /lessons"}),
        ));
    }
    let retract_route = !internal && path == "/retract";
    let pin_route = !internal && path == "/pin";
    if pin_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {ttl_secs?, branch?} to /pin to pin the memory read here, {renew: <pin>, ttl_secs?} or {release: <pin>}"}),
        ));
    }
    if remember_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {source, body, acl?} to /remember"}),
        ));
    }
    if skill_review_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {op: list, origin?, proposed?} to /skills/review, {op: get, skill} or {op: review, skill}"}),
        ));
    }
    if (learn_route || learn_status) && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {items, for?} to /learn, {episode_ids} to /learn/status"}),
        ));
    }
    if retract_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {source_prefix | source | episode_id} to /retract"}),
        ));
    }
    let brief_route = !internal && path == "/brief";
    if brief_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {subject} to /brief"}),
        ));
    }
    let advice_route = !internal && path == "/advice";
    if advice_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {question} to /advice"}),
        ));
    }
    let runs_route = !internal && (path == "/runs" || path == "/runs/reward");
    if runs_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {task, trace, used, outcome?} (or {runs: [...]}) to /runs, {run_id, reward, reason?} (or {rewards: [...]}) to /runs/reward"}),
        ));
    }
    let traces_route = !internal && path == "/advice-traces";
    if traces_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {session_id, file, lines, calls} (or {check: true}) to /advice-traces"}),
        ));
    }
    let seed_route = !internal && path == "/advice/seed";
    if seed_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {repo, sources: [{name, text}]} (or {check: true}) to /advice/seed"}),
        ));
    }
    let transcripts_route = !internal && path == "/transcripts";
    if transcripts_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {harness, repo, session_id, from, text} (or {check: true}) to /transcripts"}),
        ));
    }
    let sessions_route =
        !internal && (path == "/sessions" || path == "/sessions/end" || path == "/sessions/prs");
    if sessions_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {harness?, context?} to /sessions, {session_id, transcript?, outcome?, reward?, reason?} to /sessions/end, {repo, number, branch?, event, at?, by?} to /sessions/prs"}),
        ));
    }
    let digest_route = !internal && path == "/digest/preview";
    if digest_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {person?, week?} to /digest/preview"}),
        ));
    }
    let feedback_route = !internal && path == "/feedback";
    if feedback_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {fact_id, signal: positive|negative|very_negative, reason?} to /feedback"}),
        ));
    }
    let log_route = !internal && path == "/log_answer";
    if log_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {question, cited: [fact ids], answer?, rating?} to /log_answer"}),
        ));
    }
    let facts_route = !internal && path == "/facts";
    if facts_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {facts: [{entity, predicate, value, quote, source_episodes, valid_from?}]} to /facts"}),
        ));
    }
    let forget_route = !internal && path == "/forget";
    if forget_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {episode_id} to /forget"}),
        ));
    }
    let close_route = !internal && path == "/close";
    if close_route && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST {fact_id, reason, when?, acl?} to /close"}),
        ));
    }
    if ingest && req.method() != hyper::Method::POST {
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST episodes to /ingest"}),
        ));
    }
    if path != "/search"
        && path != "/episode"
        && path != "/document"
        && path != "/query"
        && path != "/mcp"
        && !acl_roles
        && !closure
        && !acl_feed
        && !me
        && !doctor
        && !admin
        && !team_csv
        && !installations
        && !ingest
        && !remember_route
        && !learn_route
        && !learn_status
        && !skill_review_route
        && !browse
        && !agent_route
        && !index_notes_route
        && !retract_route
        && !pin_route
        && !forget_route
        && !close_route
        && !facts_route
        && !brief_route
        && !advice_route
        && !log_route
        && !feedback_route
        && !runs_route
        && !traces_route
        && !transcripts_route
        && !seed_route
        && !sessions_route
        && !digest_route
        && !tenants_route
    {
        return Ok(reply(StatusCode::OK, json!({"ok": true})));
    }
    // Logged only: Snowflake sets it on ingress, but the token below is what proves the caller.
    let user = req
        .headers()
        .get("sf-context-current-user")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string();
    let (source, caller_token, via_iap) = state.pick(req.headers());
    // The app the call came from, for the advice log (`advice_calls`).
    let app = advice_calls::app_of(req.headers());
    // `/remember` carries a hook's whole session, `/transcripts` a part of one's transcript.
    let max_body = if ingest || remember_route || learn_route || transcripts_route || seed_route {
        MAX_INGEST_BODY
    } else if runs_route || traces_route {
        MAX_RUNS_BODY
    } else {
        MAX_BODY
    };
    if req
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
        .is_some_and(|n| n > max_body)
    {
        // What `/learn` takes is said: send large files in requests of their own (a recording in parts).
        let error = match learn_route {
            true => format!(
                "request too large: at most {} MB is added a request: send a large file in a request of its own \
                 (a recording in parts, kind \"part\")",
                MAX_INGEST_BODY >> 20
            ),
            false => "request too large".to_string(),
        };
        return Ok(reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": error }),
        ));
    }
    // Who the caller is, from the headers alone, before the body is read: a request no credential proves is
    // refused here, its body never read. Only BigQuery's service agent names its caller in the body
    // (`sessionUser`), so for it the body is read once its token is shown to be the agent's.
    let mut signed_in = None;
    let mut _under_way = None;
    if let Some(reader) = keyed {
        // The local caller, as itself and never its admin (`local_admin`); a reader key only reads, as a viewer.
        let groups: Vec<&str> = state.groups.iter().map(String::as_str).collect();
        signed_in = Some(Authed {
            who: Principal::new(SERVICE_PRINCIPAL, &groups),
            via: SignIn {
                read_only: reader,
                // A held key reads as a reader; its writes wait for the local caller's approval (`held`).
                held: keyed_caller.and_then(|k| k.held),
                ..Default::default()
            },
            admin: false,
        });
    } else if !internal {
        let Some(src) = source else {
            eprintln!("refused {path} (header user {user}): no caller credential (app {app})");
            refused(None, "-", 401, audit::Reason::NoCredential);
            return Ok(unauthorized("unauthorized"));
        };
        match request_principal(&state, src, caller_token.as_deref(), via_iap, None).await {
            // A platform key's requests are counted per tenant (`limit_key`).
            Ok(mut a) => {
                if a.via.platform.is_some() {
                    a.via.tenant = tenant_headers.tenant.clone();
                }
                signed_in = Some(a)
            }
            Err(e) if e.is::<NeedsSessionUser>() => {}
            Err(e) if upstream_failure(&e) => {
                eprintln!("sign-in unavailable for {path} (header user {user}): {e:#}");
                let mut r = reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": "sign-in is unavailable for a moment, try again"}),
                );
                r.headers_mut()
                    .insert(hyper::header::RETRY_AFTER, "5".parse().unwrap());
                return Ok(r);
            }
            Err(e) => {
                eprintln!("refused {path} (header user {user}): {e:#} (app {app})");
                refused(None, "-", 401, audit::Reason::of_401(&e.to_string()));
                return Ok(unauthorized("unauthorized"));
            }
        }
    }
    // A caller with as many requests under way as one may have is answered now, unread.
    let named_in_body = !internal && signed_in.is_none();
    if let Some(a) = &signed_in {
        if let Some(v) = refusal_voucher(&a.via) {
            let _ = voucher.set(v);
        }
        match begin(&state, a, sel_org.as_deref(), &refused).await {
            Ok(u) => _under_way = u,
            Err(r) => return Ok(*r),
        }
    }
    // Kept where this server forwards to other cells: a request that turns out to be another cell's org though
    // it didn't name it is sent there once its scope is known (`cell::forward_read`).
    let head = (!internal && cell::forwards()).then(|| {
        (
            req.method().clone(),
            req.uri().clone(),
            req.headers().clone(),
        )
    });
    // A write is charged its body's size (or what its route may take, where the length isn't said) before the body is
    // read, and holds it until answered ([`write_budget`]); one that finds no room is answered 429, unread.
    let writes = ingest
        || remember_route
        || learn_route
        || transcripts_route
        || (sessions_route && path == "/sessions/end");
    let _admitted = match writes {
        true => {
            let said = req
                .headers()
                .get(hyper::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
            match write_budget::admit(&path, said.unwrap_or(max_body)).await {
                Some(a) => Some(a),
                None => return Ok(write_budget::full()),
            }
        }
        false => None,
    };
    let body = http_body_util::Limited::new(req.into_body(), max_body)
        .collect()
        .await;
    let Ok(body) = body.map(|b| b.to_bytes()) else {
        return Ok(reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"error": "request too large"}),
        ));
    };
    // `/ingest` with the operator's admin key: into the org or team it selects, else the served scope. Any
    // other credential goes on to be authenticated like every caller; only an org's ingest key is let
    // through (below, once its scope is resolved).
    if ingest && let Ok(actor) = require_admin(&state, caller_token.as_deref()).await {
        if let Some(r) = stopped(&state, "ingest") {
            return Ok(r);
        }
        let done = if !view.is_main() || named_scope(&req_query).is_some() {
            Err(BadRequest(
                "ingest writes to main as it is now, in the org or team selected (x-memstore-org, x-memstore-team): drop the branch, snapshot and scope".into(),
            )
            .into())
        } else {
            match operator_ingest_scope(&state, sel_org.as_deref(), sel_team.as_deref()).await {
                Ok(scope) => {
                    ingest_episodes(&state, &scope, &actor, &body, None, false, false).await
                }
                Err(e) => Err(e),
            }
        };
        let (status, v) = ingest_reply(done);
        return Ok(reply(status, v));
    }
    // `/runs {import}` with the operator's admin key: into the org or team it selects ([`import_runs`]). Any other
    // credential, and any other `/runs` body, is authenticated like every caller.
    if runs_route
        && path == "/runs"
        && serde_json::from_slice::<Value>(&body).is_ok_and(|v| !v["import"].is_null())
        && let Ok(actor) = require_admin(&state, caller_token.as_deref()).await
    {
        let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if !view.is_main() || named_scope(&req_query).is_some() {
            return Ok(reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "an import writes to main as it is now, in the org or team selected (x-memstore-org, x-memstore-team): drop the branch, snapshot and scope"}),
            ));
        }
        return Ok(
            match operator_ingest_scope(&state, sel_org.as_deref(), sel_team.as_deref()).await {
                Ok(scope) => {
                    let store = state.store.read().unwrap().clone();
                    let who = Principal::new(&actor, &[]);
                    let caller = (&who, &SignIn::default(), true, false);
                    Box::pin(import_answer(&state, &store, &scope, caller, &args)).await
                }
                Err(e) => match e.downcast_ref::<BadRequest>() {
                    Some(b) => reply(StatusCode::BAD_REQUEST, json!({"error": b.0})),
                    None => {
                        eprintln!("runs import failed: {e:#}");
                        reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": "runs import failed"}),
                        )
                    }
                },
            },
        );
    }
    // `/retract` with the operator's admin key: in the org or team it selects, else the served scope. Any
    // other credential is authenticated like every caller, and answered once its scope is resolved (below).
    if retract_route && let Ok(actor) = require_admin(&state, caller_token.as_deref()).await {
        let done = match Box::pin(retract_scope(
            &state, &view, &req_query, &sel_org, &sel_team,
        ))
        .await
        {
            Ok(scope) => Box::pin(retract(&state, &scope, &actor, &body, None)).await,
            Err(e) => Err(e),
        };
        let (status, v) = retract_reply(done);
        return Ok(reply(status, v));
    }
    // `/acl` with the operator's admin key: in the org or team it selects, else the served scope. Any other credential
    // is authenticated like every caller, and answered once its scope is resolved (below), as `/retract` is.
    if acl_feed && require_admin(&state, caller_token.as_deref()).await.is_ok() {
        let scope = match Box::pin(retract_scope(
            &state, &view, &req_query, &sel_org, &sel_team,
        ))
        .await
        {
            Ok(s) => s,
            Err(e) => {
                let (status, v) = retract_reply(Err(e));
                return Ok(reply(status, v));
            }
        };
        return Ok(match change_acl(&state, &scope, &body, None).await {
            Ok(v) => reply(StatusCode::OK, v),
            // The rest changed; those that would let others read what an entity's owners must approve first
            // stayed as they were.
            Err(e) if crate::governance::OwnerApprovalRequired::refused(&e) => {
                eprintln!("acl change in part: {e:#}");
                reply(
                    StatusCode::CONFLICT,
                    json!({"error": format!("{e:#}"), "owner_approval_required": true}),
                )
            }
            Err(e) => {
                eprintln!("acl change failed: {e:#}");
                let msg = match e.downcast_ref::<BadRequest>() {
                    Some(b) => b.0.clone(),
                    None => "bad request or change failed".to_string(),
                };
                reply(StatusCode::BAD_REQUEST, json!({"error": msg}))
            }
        });
    }
    if installations {
        let (actor, only_org) = match installations_caller(&state, caller_token.as_deref()).await {
            Ok(a) => a,
            Err(e) => {
                eprintln!("installations refused: {e:#}");
                refused(None, "-", 401, audit::Reason::of_401(&e.to_string()));
                return Ok(reply(
                    StatusCode::UNAUTHORIZED,
                    json!({"error": "unauthorized"}),
                ));
            }
        };
        return Ok(
            match installation_op(&state, &actor, only_org.as_deref(), &body).await {
                Ok(v) => reply(StatusCode::OK, v),
                Err(e) => {
                    use crate::people::installations::Refused;
                    if let Some(Forbidden(m)) = e.downcast_ref::<Forbidden>() {
                        refused(None, &actor, 403, audit::Reason::AsDenied);
                        return Ok(reply(StatusCode::FORBIDDEN, json!({"error": m})));
                    }
                    let (status, msg) =
                        match (e.downcast_ref::<Refused>(), e.downcast_ref::<BadRequest>()) {
                            (Some(Refused::Bad(m)), _) | (None, Some(BadRequest(m))) => {
                                (StatusCode::BAD_REQUEST, m.clone())
                            }
                            (Some(Refused::Conflict(m)), _) => (StatusCode::CONFLICT, m.clone()),
                            (Some(Refused::NotFound(m)), _) => (StatusCode::NOT_FOUND, m.clone()),
                            (None, None) => {
                                eprintln!("installation change by {actor} failed: {e:#}");
                                crate::report::failure("installation change", &e);
                                (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    "installation change failed".to_string(),
                                )
                            }
                        };
                    reply(status, json!({"error": msg}))
                }
            },
        );
    }
    if team_csv {
        return Ok(
            match set_team(&state, caller_token.as_deref(), &body, team_clear).await {
                Ok(v) => reply(StatusCode::OK, v),
                Err(e) => match e.downcast_ref::<BadRequest>() {
                    Some(b) => reply(StatusCode::BAD_REQUEST, json!({"error": b.0})),
                    None => {
                        eprintln!("team csv refused: {e:#}");
                        refused(None, "-", 401, audit::Reason::of_401(&e.to_string()));
                        reply(StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}))
                    }
                },
            },
        );
    }
    if closure {
        return Ok(
            match set_closure(&state, caller_token.as_deref(), &body).await {
                Ok(v) => reply(StatusCode::OK, v),
                Err(e) => {
                    eprintln!("closure refused: {e:#}");
                    refused(None, "-", 401, audit::Reason::of_401(&e.to_string()));
                    reply(StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}))
                }
            },
        );
    }
    if acl_roles {
        return Ok(match acl_role_rows(&state, &body).await {
            Ok(v) => reply(StatusCode::OK, v),
            Err(e) => {
                eprintln!("acl_roles refused: {e:#}");
                reply(StatusCode::BAD_REQUEST, json!({"error": "bad request"}))
            }
        });
    }
    // The public port's caller; the internal port names one per row.
    let authed = if internal {
        None
    } else {
        let session_user = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v["sessionUser"].as_str().map(String::from));
        let Some(source) = source else {
            eprintln!("refused {path} (header user {user}): no caller credential (app {app})");
            refused(None, "-", 401, audit::Reason::NoCredential);
            return Ok(unauthorized("unauthorized"));
        };
        // Signed in from the headers above, unless the caller is named in the body.
        let signed_in = match signed_in {
            Some(a) => Ok(a),
            None => {
                request_principal(
                    &state,
                    source,
                    caller_token.as_deref(),
                    via_iap,
                    session_user.as_deref(),
                )
                .await
            }
        };
        match signed_in {
            Ok(a) => Some(a),
            // A 401 tells a client its credential is bad, and an MCP client then drops it and signs in again:
            // when what failed was ours or an upstream's, the credential stands and the client retries.
            Err(e) if upstream_failure(&e) => {
                eprintln!("sign-in unavailable for {path} (header user {user}): {e:#}");
                let mut r = reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": "sign-in is unavailable for a moment, try again"}),
                );
                r.headers_mut()
                    .insert(hyper::header::RETRY_AFTER, "5".parse().unwrap());
                return Ok(r);
            }
            Err(e) => {
                eprintln!("refused {path} (header user {user}): {e:#} (app {app})");
                refused(None, "-", 401, audit::Reason::of_401(&e.to_string()));
                return Ok(unauthorized("unauthorized"));
            }
        }
    };
    // A caller named in the body: its refusals and requests under way are counted now.
    if let Some(a) = authed.as_ref().filter(|_| named_in_body) {
        if let Some(v) = refusal_voucher(&a.via) {
            let _ = voucher.set(v);
        }
        match begin(&state, a, sel_org.as_deref(), &refused).await {
            Ok(u) => _under_way = u,
            Err(r) => return Ok(*r),
        }
    }
    let (who, via, superuser) = match authed {
        Some(a) => (Some(a.who), a.via, a.admin),
        None => (None, SignIn::default(), false),
    };
    // The operator's admin key, in an org it selected on a route that only reads, reads there at the level of the
    // org's admins (what the org shares with everyone, and their views), with its reads audited in the operator's view
    // ([`operator_reads`]). It doesn't read what people keep to themselves: only the operator's own sign-in does.
    // Anywhere else (a write, a team, no org selected) it is what it was.
    let key_reads = operator_key_reads(&via, superuser, &path, sel_org.as_deref(), &req_query);
    let via = match key_reads {
        true => SignIn {
            operator: true,
            ..via
        },
        false => via,
    };
    // The tenant headers are a platform key's: from anyone else they are refused, never ignored.
    if tenant_headers.any() && via.platform.is_none() {
        return Ok(reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "x-memstore-tenant and x-memstore-user are a platform key's headers"}),
        ));
    }
    crate::phases::mark("signed in");
    // Each key and each person has a bucket, keyed by what authenticated them (a key's hash, the
    // verified identity), never by anything the request merely says.
    if let Some(w) = &who
        && let Some((class, id)) = limit_key(&state, w, &via, superuser)
        && let Err(wait) = state.limiter.take(class, &id, request_cost(&path, &body))
    {
        let org = member_org(&state, Some(w), &via, sel_org.as_deref()).await;
        refused(org, w.user(), 429, audit::Reason::RateLimited);
        state
            .metrics
            .rate_limited
            .with_label_values(&[class.as_str()])
            .inc();
        let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
        let mut r = reply(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"error": "rate limited", "retry_after_secs": secs}),
        );
        r.headers_mut().insert(
            hyper::header::RETRY_AFTER,
            secs.to_string().parse().unwrap(),
        );
        return Ok(r);
    }
    // `x-memstore-as` from anyone but a recorder key, and a recorder key without it, are refused.
    if let Some(r) = recorder_refusal(
        &state,
        route,
        (who.as_ref(), &via),
        acting_as.as_deref(),
        (superuser, me),
        sel_org.as_deref(),
        &path,
    )
    .await
    {
        return Ok(r);
    }
    // A personal key is a person's bearer outside any sign-in: it reaches their memory, and nothing that
    // manages, bulk-loads or retracts it.
    if let Some(k) = via.key.as_ref().filter(|k| k.owner.is_some())
        && !PERSONAL_KEY_ROUTES.contains(&path.as_str())
    {
        let org = member_org(&state, who.as_ref(), &via, sel_org.as_deref()).await;
        refused(org, &k.user(), 403, audit::Reason::PersonalKeyRoute);
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({"error": format!("a personal key reaches {} only", PERSONAL_KEY_ROUTES.join(", "))}),
        ));
    }
    // A provisioner key (a sign-up service's) reaches `/admin` alone: it reads and writes no memory.
    if via.provisioner.is_some() && path != "/admin" {
        let w = who.as_ref().map_or("-", |w| w.user());
        refused(None, w, 403, audit::Reason::AdminDenied);
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({"error": "a provisioner key reaches /admin only"}),
        ));
    }
    // `/tenants` is a platform key's; a platform key goes no further as itself. It is answered here (`/tenants`,
    // `/me`, `/admin`, a refusal), or from here on the request is its tenant's member's, or the tenant's own, in the
    // tenant's org, whatever else it names.
    if tenants_route && via.platform.is_none() {
        let w = who.as_ref().map_or("-", |w| w.user());
        refused(None, w, 403, audit::Reason::AdminDenied);
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({"error": "/tenants is a platform key's"}),
        ));
    }
    let (who, via, sel_org, sel_team, tenant_acting, body) = match via.platform.is_some() {
        false => (who, via, sel_org, sel_team, None, body),
        true => {
            let selects = sel_org.is_some()
                || sel_team.is_some()
                || named_scope(&req_query).is_some()
                || !view.is_main();
            let r = tenants::Request {
                path: &path,
                method: &method,
                query: &req_query,
                headers: &tenant_headers,
                selects,
                route,
            };
            match Box::pin(tenants::enter(&state, r, via, body)).await {
                tenants::Entered::Reply(r) => return Ok(r),
                tenants::Entered::As {
                    who,
                    via,
                    org,
                    acting,
                    body,
                } => (Some(who), *via, Some(org), None, acting, body),
            }
        }
    };
    if admin {
        let who = who.expect("public port");
        // An `/admin` request is about the org it names (else the one selected): the audit's only if the
        // caller belongs to it.
        let req = serde_json::from_slice::<Value>(&body).unwrap_or_default();
        let named = req["org"].as_str().map(String::from);
        let org = named.as_deref().or(sel_org.as_deref());
        // A read of the directory alone is every cell's (the directory is in the shared catalog): answered by the
        // server asked, so it answers while the org's cell is down.
        let anywhere = directory_read(&req);
        // An op on another cell's org is that cell's to do, where the org's memory is: sent there whatever the op
        // (a delete, a forget, a schema, a new org's tables). A forget in every org is each cell's in its own.
        if let Some((method, uri, headers)) = &head {
            if let Some(o) = named.as_deref().filter(|o| !anywhere && cell::elsewhere(o)) {
                let to = cell::forward_read((o, None), method, uri, headers.clone(), body.clone());
                return Ok(to.await);
            }
            if req["op"] == "forget_user" && named.is_none() && superuser {
                let head = (method, uri, headers);
                return Ok(forget_everywhere(&state, &who, &via, &req, head).await);
            }
        }
        // Named here but not this cell's (a request sent to the wrong cell, or naming one org in its header and
        // another in its body): refused before anything changes.
        if let Some(o) = named
            .as_deref()
            .filter(|o| !anywhere && !memstore_core::cell::holds_org(o))
        {
            return Ok(misdirected(o));
        }
        return Ok(
            match directory_change(&state, &who, &via, superuser, &body).await {
                Ok(v) => {
                    record_signin(&state, &who, &via, org);
                    // A Studio list of the org's activity, noted beside its reader for a new server to make again, as
                    // a read of the org an alias names.
                    if let Some(named) = named.as_deref()
                        && req["op"] == "activity"
                    {
                        let store = state.store.read().unwrap().clone();
                        if let Ok(f) = store.directory_behind().await
                            && let Some(org) = f.dir.org_named(named)
                        {
                            home_readers::admin_read(&state, org, &who, &via, superuser, &req);
                        }
                    }
                    reply(StatusCode::OK, v)
                }
                // A dream job asked for an org past its limits (`dream_jobs::handle`).
                Err(ref e) if let Some(l) = crate::limits::LimitReached::of(e) => {
                    reply(limit_status(l), l.body())
                }
                Err(e) => {
                    eprintln!("directory change by {} refused: {e:#}", who.user());
                    match e.downcast_ref::<crate::people::directory::Refused>() {
                        Some(r) => {
                            let why = if via.key.is_some() {
                                audit::Reason::ServiceKeyAdmin
                            } else if (req["op"] == "audit" && req["operator"] == true)
                                || req["op"] == "support_event"
                            {
                                audit::Reason::OperatorOnly
                            } else if req["op"] == "audit" {
                                audit::Reason::AuditDenied
                            } else {
                                audit::Reason::AdminDenied
                            };
                            let mine = member_org(&state, Some(&who), &via, org).await;
                            refused(mine, who.user(), 403, why);
                            reply(StatusCode::FORBIDDEN, json!({"error": r.0}))
                        }
                        // An org of another cell's, found only once the change was under way (a forget's
                        // orgs): refused before that org was touched, and answered as its cell's.
                        None if memstore_core::cell::is_other_cell(&e) => json_reply(
                            StatusCode::MISDIRECTED_REQUEST,
                            json!({"error": format!("{e:#}")}),
                        ),
                        // A request no one could make as it is (a value out of range, a name that can't be
                        // one): the caller fixes the request, so it says what is wrong, and refuses no one.
                        // Before the busy check, which reads the error's text, and this echoes the request.
                        None if let Some(bad) =
                            e.downcast_ref::<crate::people::directory::Invalid>() =>
                        {
                            reply(StatusCode::BAD_REQUEST, json!({"error": bad.0}))
                        }
                        // The catalog or the object store refused for load (BigLake's 429, a 503): refused no
                        // one, so not audited as a refusal, and asked again after the wait the upstream named.
                        None if memstore_core::is_transient(&e) => {
                            let message = match e.downcast_ref::<crate::people::directory::Busy>() {
                                Some(b) => b.0.clone(),
                                None => "the catalog is busy: try again shortly".into(),
                            };
                            let mut r =
                                reply(StatusCode::SERVICE_UNAVAILABLE, json!({"error": message}));
                            let wait = memstore_core::wait_hint(&e).as_secs().max(1);
                            r.headers_mut()
                                .insert(hyper::header::RETRY_AFTER, wait.into());
                            r
                        }
                        None => reply(
                            StatusCode::BAD_REQUEST,
                            json!({"error": "bad request or change failed"}),
                        ),
                    }
                }
            },
        );
    }
    // A directory key manages its org's people through `/admin` (above) and reads and writes no memory: no
    // other route is its.
    if let (Some(w), Some(k)) = (&who, via.directory_key()) {
        let why = format!(
            "{} is a directory key: it manages org {}'s members and teams through /admin only, and reads and writes no memory",
            k.user(),
            k.org
        );
        eprintln!("refused {path} for {}: {why} (app {app})", w.user());
        let mine = member_org(&state, Some(w), &via, None).await;
        refused(mine, w.user(), 403, audit::Reason::DirectoryKeyData);
        return Ok(reply(StatusCode::FORBIDDEN, json!({"error": why})));
    }
    // Which memory: the org or team the caller selected, if they belong to it; on the dev loop's server, any
    // scope a request names.
    let scope = match (&who, named_scope(&req_query)) {
        (Some(w), Some(named)) if named == "mine" => mine_scope(&state, w, &via).await,
        (_, Some(named)) => any_scope(&state, &named).await,
        (None, None) => Ok(state.scope.clone()),
        (Some(w), None) => {
            select_scope(&state, w, &via, sel_org.as_deref(), sel_team.as_deref()).await
        }
    };
    crate::phases::mark("scope");
    // The directory resolved the scope from the caller's membership, so they read what is shared with their
    // whole org (`group:<org>.all`, `auth::acl::org_wide`): a person, an org's key and anyone the org admits by
    // domain or provider group alike. The scope still bounds what they read, and a key's role what it may do.
    let who = match (who, &scope) {
        (Some(mut w), Ok(s))
            if named_scope(&req_query).is_none()
                && !state.fixed()
                && through_directory(&state, &via, sel_org.as_deref(), sel_team.as_deref()) =>
        {
            if let Some(org) = s.org_name() {
                let all = auth::acl::org_wide(org);
                if !w.groups().contains(&all) {
                    w.add_groups([all]);
                }
                // An operator, as the platform's support, reads all of the org's memory: what its people keep to
                // themselves or share with a few too, not only what is shared with the whole org. Its own sign-in
                // only, never a key made from it, nor the operator's admin key (`operator_key_reads`).
                if (operator_reads(&via) || super_admin_reads(&via)) && !key_reads {
                    w = w.reading_all();
                }
            }
            Some(w)
        }
        (w, _) => w,
    };
    // The directory resolved the scope, so a person is a member of its org.
    if let (Some(w), Ok(s)) = (&who, &scope) {
        record_signin(&state, w, &via, s.org_name());
    }
    if me {
        let who = who.expect("public port");
        let store = state.store.read().unwrap().clone();
        let dir = crate::people::directory::Directory::load(&store).await;
        if let Err(e) = &dir {
            eprintln!("directory unavailable: {e:#}");
        }
        // An ingest key learns who it is and where it writes, nothing about the org.
        let reads = via.may_read();
        let memberships = dir
            .as_ref()
            .ok()
            .filter(|_| reads)
            .map_or(json!({}), |d| d.memberships(who.user(), &via));
        // What each of their orgs is shown as, and the other names that select it (`set_names`): `join --org` takes
        // an alias as the org it is one of. Their own orgs' only.
        let names: serde_json::Map<String, Value> = match (&dir, memberships.as_object()) {
            (Ok(d), Some(m)) => m
                .keys()
                .filter_map(|o| d.orgs.get(o).map(|org| (o, org)))
                .filter(|(_, org)| org.display_name.is_some() || !org.aliases.is_empty())
                .map(|(o, org)| {
                    (
                        o.clone(),
                        json!({"display_name": org.display_name, "aliases": org.aliases}),
                    )
                })
                .collect(),
            _ => Default::default(),
        };
        // The orgs this person asked to join and no admin has answered yet (`request_join`).
        let pending: Vec<String> = dir
            .as_ref()
            .ok()
            .filter(|_| via.person && via.verified_email)
            .map(|d| d.pending_of(who.user()))
            .unwrap_or_default();
        // A sign-in through the Auth0 tenant for no Organization: where the person belongs, to sign in to.
        let auth0_orgs: Vec<Value> = dir
            .as_ref()
            .map(|d| d.auth0_orgs_of(who.user(), &via))
            .unwrap_or_default()
            .into_iter()
            .map(|(org, auth0_org)| json!({"org": org, "auth0_org": auth0_org}))
            .collect();
        // An unverified password sign-in the org doesn't let in yet: its admins are asked (once), and the
        // console says so instead of showing an empty org.
        let signin = match &dir {
            Ok(d) => signin::on_me(&state, who.user(), &via, d).await,
            Err(_) => None,
        };
        let profile = match (&dir, &scope) {
            (Ok(d), Ok(s)) if reads => json!(
                s.org_name()
                    .and_then(|o| d.orgs.get(o))
                    .and_then(|o| o.profile.as_ref())
            ),
            _ => Value::Null,
        };
        // The org this request is in (its scope's), and what the caller may do in each org they belong to, each as
        // the ops it names decide it, from the directory alone: a page shows a section to whoever its calls would
        // answer, without trying them, and an org whose cell is down still says (none is named to ask).
        // - `admin`: the org admins' reads (`activity`, `advice_trail`, branches, traces): its admin, or an admin key;
        // - `activity`: whether the org shows its people's activity, without which `activity` and `advice_trail`
        //   are refused to its admins too;
        // - `review`: owner review and the entity graph (`entity_owners`, proposals, conflicts): whoever reads the org;
        // - `lessons`: what the memory learned (`/lessons`): whoever reads the org;
        // - `advice_everyone`: every person's own advice at once (`advice_usage` with `"person": "*"`): the
        //   platform's operator, or a super admin, signed in as themselves, who read all of the org's memory.
        // `/admin` itself is refused to every key (a directory key manages its org's members only), to a provisioner
        // and on a server that identifies no one.
        let org = scope.as_ref().ok().and_then(|s| s.org_name());
        let capabilities: serde_json::Map<String, Value> = match &dir {
            Ok(d) => {
                let manages = !(state.fixed() && via.local_admin.is_none())
                    && via.provisioner.is_none()
                    && via.key.is_none();
                let orgs = memberships.as_object().into_iter().flat_map(|m| m.keys());
                let reads_all = manages && (operator_reads(&via) || super_admin_reads(&via));
                orgs.map(|o| {
                    let member = d.resolve(who.user(), &via, Some(o), None).is_ok();
                    let can = json!({
                        "admin": manages && (superuser || d.is_admin(who.user(), &via, o)),
                        "activity": d.shows_activity(o),
                        "review": manages && member,
                        "lessons": reads && member,
                        "advice_everyone": reads_all && reads,
                    });
                    (o.clone(), can)
                })
                .collect()
            }
            Err(_) => Default::default(),
        };
        let (scope, refused) = match &scope {
            Ok(s) => (json!(s.to_string()), Value::Null),
            Err(e) => (Value::Null, json!(e.to_string())),
        };
        return Ok(reply(
            StatusCode::OK,
            // `admin`: may manage orgs (an admin key, or an operator; the control plane's operator screens).
            // `super_admin`: an admin of every org as the platform's engineer (the directory's `access`), whatever
            // each org's member list says, so the console can say why rather than show a role no one gave them.
            json!({"user": who.user(), "groups": who.groups(), "admin": superuser || via.operator,
                   "super_admin": super_admin_reads(&via), "scope": scope,
                   "refused": refused, "memberships": memberships, "names": names, "profile": profile,
                   "signed_in_for": via.orgs, "provider_groups": via.groups, "api_key": via.key,
                   "auth0_orgs": auth0_orgs, "pending": pending, "signin": signin, "org": org,
                   "capabilities": capabilities}),
        ));
    }
    if let Ok(s) = &scope {
        crate::log_org::set(s.org_name());
    }
    let scope = match scope {
        Ok(s) => s,
        // The catalog or the object store failed (BigLake throttles a burst of reads, as when every pod restarts
        // at once): not a refusal, which a client takes for "not a member", but a moment to wait.
        Err(e) if upstream_failure(&e) => {
            eprintln!("scope unavailable for {path} ({user}): {e:#}");
            let mut r = reply(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": "memory is unavailable for a moment, try again"}),
            );
            r.headers_mut()
                .insert(hyper::header::RETRY_AFTER, "5".parse().unwrap());
            return Ok(r);
        }
        Err(e) => {
            // A person's MCP client that named no org, where the directory holds them in several or none: told
            // what to do in MCP rather than refused, which a client takes for a broken server.
            // Still a refusal of memory: audited as one.
            if path == "/mcp"
                && named_scope(&req_query).is_none()
                && let Some(w) = &who
                && let Some(lobby) =
                    mcp_lobby(&state, w, &via, sel_org.as_deref(), sel_team.as_deref()).await
            {
                eprintln!(
                    "{path} for {user}: no org settled ({e:#}), answered from the lobby (app {app})"
                );
                refused(None, w.user(), 403, audit::Reason::NotMember);
                return Ok(match lobby::answer(&state, w, &via, &lobby, &body).await {
                    Some(v) => reply(StatusCode::OK, v),
                    None => reply(StatusCode::ACCEPTED, json!({})),
                });
            }
            eprintln!("refused {path} for {user}: {e:#} (app {app})");
            let why = if e.to_string().contains("own identity provider") {
                audit::Reason::ProviderRequired
            } else {
                audit::Reason::NotMember
            };
            let mine = member_org(&state, who.as_ref(), &via, sel_org.as_deref()).await;
            let who = who.as_ref().map_or("-", |w| w.user());
            refused(mine, who, 403, why);
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": e.to_string()}),
            ));
        }
    };
    // Another cell's org that the request didn't name (the caller's key or membership chose it): answered by
    // that cell, never loaded here. Said once an hour per caller and route, so the caller can be made to name it
    // and its silence after a fix shows the fix took.
    if let Some((method, uri, headers)) = head
        && sel_org.is_none()
        && named_scope(&req_query).is_none()
        && let Some(org) = scope.org_name()
        && cell::elsewhere(org)
    {
        static SAID: std::sync::LazyLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> =
            std::sync::LazyLock::new(Default::default);
        let caller = who.as_ref().map_or("-", |w| w.user()).to_string();
        let now = std::time::Instant::now();
        let due = match SAID.lock().unwrap().entry(format!("{caller} {route}")) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                let due = now.duration_since(*e.get()) >= Duration::from_secs(3600);
                if due {
                    e.insert(now);
                }
                due
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(now);
                true
            }
        };
        if due {
            eprintln!(
                "{route} by {caller} named no org (x-memstore-org or ?org=): it is {org}'s, sent to its cell"
            );
        }
        // A team key's scope is its team's: named too, or that cell would read the org named alone.
        let team = match &scope {
            Scope::Team(id) => id.split_once('/').map(|(_, team)| team),
            _ => None,
        };
        return Ok(cell::forward_read((org, team), &method, &uri, headers, body.clone()).await);
    }
    // Another cell's org is never served here, whatever brought it (the internal port, `?scope=`, a request
    // sent to the wrong cell): its memory stays out of this server, as its store would refuse it anyway.
    if let Some(org) = scope
        .org_name()
        .filter(|o| !memstore_core::cell::holds_org(o))
    {
        return Ok(match cell::is_default() {
            true => cell::unavailable(org),
            false => misdirected(org),
        });
    }
    // `x-memstore-as`, from a recorder key (or the one caller of a server that identifies no one, as is): from
    // here on the request is the member's, read and written as theirs, and counted as theirs.
    let (who, via, acting) = match (&acting_as, who) {
        (Some(named), Some(w)) => {
            let named_scope = named_scope(&req_query).is_some();
            // A tool call is recorded under its tool, as a caller's own is; a message that runs none, under nothing.
            let used = match path == "/mcp" {
                true => acting_tool_call(&body, true),
                false => Some((route, !advice_route)),
            };
            let req = (route, path.as_str(), used);
            match acting_for(&state, req, (&w, &via), &scope, named_scope, named).await {
                Ok((person, as_via)) => {
                    let acting = Some(person.user().to_string());
                    (Some(person), as_via, acting)
                }
                Err(r) => return Ok(r),
            }
        }
        // A platform's member on the session, advice and runs routes is acted for as a recorder key acts for one.
        (_, w) => (w, via, tenant_acting),
    };
    // A viewer of this scope's org (or someone who is only ever a viewer, on their own scope) only reads: as a
    // reader key, they write no memory and record no runs, votes or sessions. Their personal key too; a service
    // key has a role of its own. Unsure (the directory unreadable), they only read.
    let mut via = via;
    if let Some(w) = &who
        && !state.fixed()
        && via.key.as_ref().is_none_or(|k| k.owner.is_some())
        && (matches!(scope, Scope::User(_))
            || through_directory(&state, &via, sel_org.as_deref(), sel_team.as_deref()))
    {
        let store = state.store.read().unwrap().clone();
        match store.directory_behind().await {
            Ok(f) => via.read_only = f.dir.reads_only(w.user(), &via, &scope),
            // The catalog throttled or failed: a moment to wait, as for the scope itself, never a refusal.
            Err(e) if upstream_failure(&e) => {
                eprintln!("{path} for {}: directory unavailable: {e:#}", w.user());
                let mut r = reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": "memory is briefly unavailable: try again"}),
                );
                r.headers_mut()
                    .insert(hyper::header::RETRY_AFTER, "5".parse().unwrap());
                return Ok(r);
            }
            // Unsure whether they may write: they only read.
            Err(e) => {
                eprintln!(
                    "{path} for {}: directory unread, reads only: {e:#}",
                    w.user()
                );
                via.read_only = true;
            }
        }
    }
    if doctor {
        let Some(who) = who else {
            return Ok(reply(StatusCode::NOT_FOUND, json!({"error": "not here"})));
        };
        return Ok(match doctor_report(&state, &who, &via, &scope).await {
            Ok(v) => reply(StatusCode::OK, v),
            Err(e) => {
                eprintln!("doctor failed: {e:#}");
                crate::report::failure("doctor", &e);
                reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "doctor failed"}),
                )
            }
        });
    }
    // `/pin`: pin the memory this request reads (its scope and branch, as they are now) for a long-running reader,
    // renew a pin, or release one (`crate::pins`). Anyone who may read here may take one: it holds nothing they
    // couldn't read, and reads through it still go by their own access. Only who took it (or the operator) renews or
    // releases it.
    if pin_route {
        let Some(who) = who else {
            return Ok(reply(StatusCode::NOT_FOUND, json!({"error": "not here"})));
        };
        if !via.may_read() {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": format!("{} only writes: it is an ingest key, and a pin is for reading", who.user())}),
            ));
        }
        let args: Value = match body.iter().all(u8::is_ascii_whitespace) {
            true => json!({}),
            false => match serde_json::from_slice::<Value>(&body) {
                Ok(v) if v.is_object() => v,
                _ => {
                    return Ok(reply(
                        StatusCode::BAD_REQUEST,
                        json!({"error": "the body is a JSON object: {ttl_secs?, branch?}, {renew, ttl_secs?} or {release}"}),
                    ));
                }
            },
        };
        let ttl = args["ttl_secs"].as_u64();
        let store = state.store.read().unwrap().clone();
        let me = who.user().to_string();
        let mine = |p: &crate::pins::Pin| superuser || p.by == me;
        let done = if let Some(id) = args["renew"].as_str() {
            store.renew_pin(&scope, id, &mine, ttl).await
        } else if let Some(id) = args["release"].as_str() {
            store.release_pin(&scope, id, &mine).await
        } else if view.at.is_some() {
            Err(crate::pins::Refused(
                crate::pins::Why::Bad,
                "a pin holds a branch as it is now: drop the snapshot or pin (x-memstore-at, ?at=)"
                    .into(),
            )
            .into())
        } else {
            let branch = view
                .branch
                .clone()
                .or_else(|| args["branch"].as_str().map(str::to_string))
                .unwrap_or_else(|| MAIN.to_string());
            store.take_pin(&scope, &branch, &me, ttl).await
        };
        return Ok(match done {
            Ok(p) => reply(
                StatusCode::OK,
                json!({"pin": p.id, "scope": p.scope, "branch": p.branch, "heads": p.heads,
                       "at": audit::rfc3339(p.at), "expires_at": audit::rfc3339(p.expires_at),
                       "until": audit::rfc3339(p.until), "released": p.released,
                       "read_with": format!("x-memstore-at: {}", p.id)}),
            ),
            Err(e) => match e.downcast_ref::<crate::pins::Refused>() {
                Some(r) => {
                    let code = match r.0 {
                        crate::pins::Why::Unknown => StatusCode::NOT_FOUND,
                        crate::pins::Why::Dead => StatusCode::GONE,
                        crate::pins::Why::NotYours => StatusCode::FORBIDDEN,
                        crate::pins::Why::Bad => StatusCode::BAD_REQUEST,
                    };
                    reply(code, json!({"error": r.1}))
                }
                None => {
                    eprintln!("pin failed for {me}: {e:#}");
                    crate::report::failure("pin", &e);
                    reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "pin failed"}),
                    )
                }
            },
        });
    }
    // `/acl` by anyone but the operator (answered above): an admin of the org whose memory the request selected, or that
    // org's (or team's) ingest key in its own memory, which changes readers only of what it could write
    // (`change_acl`): what a connector does when an admin changes who reads one of its sources, for what it wrote
    // before. Nobody else: a member, a writer or reader key, another org's key.
    if acl_feed {
        use crate::people::directory::KeyRole;
        let person = who.clone();
        let who = who.as_ref().map_or("-", |w| w.user()).to_string();
        let scope = scope.clone();
        let own = via.key.as_ref().map(|k| match &k.team {
            Some(t) => Scope::team(&k.org, t),
            None => Scope::org(&k.org),
        });
        let ingest_key = matches!((&via.key, own), (Some(k), Some(Ok(own)))
            if k.role == KeyRole::Ingest
                && own == scope
                && named_scope(&req_query).is_none()
                && !matches!(scope, Scope::Org | Scope::User(_)));
        let org_admin = !ingest_key
            && via.key.is_none()
            && named_scope(&req_query).is_none()
            && match scope.org_name() {
                Some(org) => {
                    let store = state.store.read().unwrap().clone();
                    Box::pin(crate::people::directory::Directory::load(&store))
                        .await
                        .is_ok_and(|d| d.is_admin(&who, &via, org))
                }
                None => false,
            };
        if !ingest_key && !org_admin && !superuser {
            let why = format!(
                "{who} may not change readers in {scope}: its admins may, and its own ingest key of what it writes"
            );
            eprintln!("refused {path} for {who}: {why} (app {app})");
            let mine = member_org(&state, None, &via, scope.org_name()).await;
            refused(mine, &who, 403, audit::Reason::AdminDenied);
            return Ok(reply(StatusCode::FORBIDDEN, json!({"error": why})));
        }
        if !view.is_main() {
            return Ok(reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "a change of readers is on main as it is now: drop the branch and snapshot (at)"}),
            ));
        }
        record_use(&state, person.as_ref(), &via, &scope, "/acl", true).await;
        let limited = via.key.as_ref().filter(|_| ingest_key);
        return Ok(match change_acl(&state, &scope, &body, limited).await {
            Ok(v) => reply(StatusCode::OK, v),
            Err(e) if e.downcast_ref::<Forbidden>().is_some() => {
                let Forbidden(m) = e.downcast_ref::<Forbidden>().unwrap();
                refused(None, &who, 403, audit::Reason::AdminDenied);
                reply(StatusCode::FORBIDDEN, json!({"error": m}))
            }
            Err(e) if crate::governance::OwnerApprovalRequired::refused(&e) => reply(
                StatusCode::CONFLICT,
                json!({"error": format!("{e:#}"), "owner_approval_required": true}),
            ),
            Err(e) => {
                eprintln!("acl change in {scope} by {who} failed: {e:#}");
                let msg = match e.downcast_ref::<BadRequest>() {
                    Some(b) => b.0.clone(),
                    None => "bad request or change failed".to_string(),
                };
                reply(StatusCode::BAD_REQUEST, json!({"error": msg}))
            }
        });
    }
    // `/retract` by anyone but the operator (answered above): an admin of the org whose memory the request
    // selected, or that org's (or team's) ingest key in its own memory, which may retract only what it could
    // write (`retract`). Nobody else: a member, a writer or reader key, another org's key.
    if retract_route {
        use crate::people::directory::KeyRole;
        let person = who.clone();
        let who = who.as_ref().map_or("-", |w| w.user()).to_string();
        let scope = scope.clone();
        let own = via.key.as_ref().map(|k| match &k.team {
            Some(t) => Scope::team(&k.org, t),
            None => Scope::org(&k.org),
        });
        let ingest_key = matches!((&via.key, own), (Some(k), Some(Ok(own)))
            if k.role == KeyRole::Ingest
                && own == scope
                && named_scope(&req_query).is_none()
                && !matches!(scope, Scope::Org | Scope::User(_)));
        let org_admin = !ingest_key
            && via.key.is_none()
            && named_scope(&req_query).is_none()
            && match scope.org_name() {
                Some(org) => {
                    let store = state.store.read().unwrap().clone();
                    Box::pin(crate::people::directory::Directory::load(&store))
                        .await
                        .is_ok_and(|d| d.is_admin(&who, &via, org))
                }
                None => false,
            };
        if !ingest_key && !org_admin && !superuser {
            let why = format!(
                "{who} may not retract in {scope}: its admins may, and its own ingest key what it writes"
            );
            eprintln!("refused {path} for {who}: {why} (app {app})");
            let mine = member_org(&state, None, &via, scope.org_name()).await;
            refused(mine, &who, 403, audit::Reason::AdminDenied);
            return Ok(reply(StatusCode::FORBIDDEN, json!({"error": why})));
        }
        if !view.is_main() {
            return Ok(reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "a retract is on main as it is now: drop the branch and snapshot (at)"}),
            ));
        }
        record_use(&state, person.as_ref(), &via, &scope, "/retract", true).await;
        let limited = via.key.as_ref().filter(|_| ingest_key);
        let done = Box::pin(retract(&state, &scope, &who, &body, limited)).await;
        let (status, v) = retract_reply(done);
        return Ok(reply(status, v));
    }
    // `/ingest` with an org's key (the operator's was answered above): an `ingest` key writes into its own
    // org's memory, or its team's, as the directory resolved it for the selection; a key that selected another
    // org or team was refused there. And `serve --local`'s one caller (`SignIn::local_admin`), who owns the memory
    // it serves, into that memory: the person bringing in what they already have (their chat history, a folder of
    // notes), each record under its own source and dated when it happened. Nobody else ingests: a writer key (an
    // agent's: it writes notes under its own name through `/remember`, never records posing as a connector's
    // source), a reader key, a file key, a person (who writes through `/remember`, which keeps their ACLs to entries
    // they hold).
    if ingest {
        use crate::people::directory::KeyRole;
        let person = who.clone();
        let who = who.as_ref().map_or("-", |w| w.user()).to_string();
        let own = via.key.as_ref().map(|k| match &k.team {
            Some(t) => Scope::team(&k.org, t),
            None => Scope::org(&k.org),
        });
        // A platform's tenant ingests into its own org: `tenants::enter` put the request there, and nowhere else.
        let tenant_ingest = via.key.is_none()
            && via.platform.is_some()
            && named_scope(&req_query).is_none()
            && scope
                .org_name()
                .is_some_and(|o| via.orgs.as_ref().is_some_and(|b| b.contains(o)));
        // The local caller, into the memory the server serves and nowhere else. Only the server sets
        // `local_admin`, for its fixed caller on a loopback-only server's own port; a key's port never does.
        let local_ingest = via.key.is_none()
            && via.local_admin.is_some()
            && via.local_admin.as_deref() == scope.org_name()
            && scope == state.scope
            && named_scope(&req_query).is_none();
        let refusal = match (&via.key, own) {
            (None, _) if tenant_ingest || local_ingest => None,
            (None, _) => Some(format!(
                "{who} can't ingest: /ingest takes an org's ingest key, or the operator's admin key"
            )),
            (Some(k), _) if k.role != KeyRole::Ingest => Some(format!(
                "{who} is a {} key: only an org's ingest key may ingest (a writer key remembers through /remember)",
                k.role.as_str()
            )),
            // The key's own memory, and nothing else: never the served scope a `?scope=` names.
            (Some(_), Some(Ok(own)))
                if own == scope
                    && named_scope(&req_query).is_none()
                    && !matches!(scope, Scope::Org | Scope::User(_)) =>
            {
                None
            }
            (Some(_), _) => Some(format!("{who} ingests into its own org's memory only")),
        };
        if let Some(why) = refusal {
            eprintln!("refused {path} for {who}: {why} (app {app})");
            let mine = member_org(&state, None, &via, None).await;
            let reason = match &via.key {
                Some(k) if k.role == KeyRole::Reader => audit::Reason::NotAdminKey,
                Some(_) => audit::Reason::NotMember,
                None => audit::Reason::NotAdminKey,
            };
            refused(mine, &who, 403, reason);
            return Ok(reply(StatusCode::FORBIDDEN, json!({"error": why})));
        }
        if !view.is_main() {
            return Ok(reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "ingest writes to main as it is now: drop the branch and snapshot (at)"}),
            ));
        }
        record_use(&state, person.as_ref(), &via, &scope, "/ingest", true).await;
        if let Some(r) = stopped(&state, "ingest") {
            return Ok(r);
        }
        // The org's own limits (`crate::limits`): past its expiry it takes no new memory.
        if let Some(l) = crate::limits::write_gate(scope.org_name()) {
            return Ok(reply(limit_status(&l), l.body()));
        }
        let (status, v) = ingest_reply(
            ingest_episodes(
                &state,
                &scope,
                &who,
                &body,
                via.key.as_ref(),
                tenant_ingest,
                local_ingest,
            )
            .await,
        );
        return Ok(reply(status, v));
    }
    if remember_route || forget_route || close_route || facts_route || learn_route {
        let Some(who) = who else {
            return Ok(reply(StatusCode::NOT_FOUND, json!({"error": "not here"})));
        };
        if !view.is_main() {
            return Ok(reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "a write goes to main as it is now: drop the branch and snapshot (at)"}),
            ));
        }
        let writes = writes_for(
            &state,
            &via,
            &scope,
            sel_org.as_deref(),
            sel_team.as_deref(),
        );
        // A held key's note waits in the held queue for the person's approval (`held`); its other writes stay refused.
        if let Some(app) = via.held.as_deref()
            && writes == Writes::Scope
            && !(forget_route || close_route || facts_route || learn_route)
        {
            let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let store = state.store.read().unwrap().clone();
            return Ok(
                match held::note(&state, &store, &who, &via, app, &args).await {
                    Ok(held::Noted::Held(id, said)) => reply(
                        StatusCode::ACCEPTED,
                        json!({"held": id, "approval": "waiting", "message": said}),
                    ),
                    // Its app's writes are approved automatically: written as any other note's.
                    Ok(held::Noted::Kept {
                        episode,
                        readers,
                        said,
                    }) => reply(
                        StatusCode::OK,
                        json!({"episode_id": episode, "scope": scope.to_string(), "readers": readers, "approval": "automatic", "message": said}),
                    ),
                    Err(e) => match e.downcast_ref::<ToolError>() {
                        Some(m) => reply(StatusCode::BAD_REQUEST, json!({"error": m.0})),
                        None => {
                            eprintln!("held /remember failed: {e:#}");
                            reply(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                json!({"error": "the note couldn't be held"}),
                            )
                        }
                    },
                },
            );
        }
        if !via.may_write() || writes == Writes::No {
            let why = if via.may_write() {
                format!("{scope} isn't written here: its memory comes from ingest")
            } else {
                reads_only_why(&who, &via, None)
            };
            eprintln!("refused {path} for {}: {why} (app {app})", who.user());
            return Ok(reply(StatusCode::FORBIDDEN, json!({"error": why})));
        }
        let written = match (forget_route, close_route, facts_route, learn_route) {
            (true, _, _, _) => "/forget",
            (_, true, _, _) => "/close",
            (_, _, true, _) => "/facts",
            (_, _, _, true) => "/learn",
            _ => "/remember",
        };
        record_use(&state, Some(&who), &via, &scope, written, true).await;
        // These read what they write about (the fact, the cited text): an ingest key, which writes only,
        // may not use them, or their answers would tell it about text it may not read.
        if (close_route || facts_route || learn_route) && !via.may_read() {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": format!("{} only writes: it is an ingest key", who.user())}),
            ));
        }
        if facts_route {
            // Facts written by hand are new memory, which an expired org takes no more of.
            if let Some(l) = crate::limits::write_gate(scope.org_name()) {
                return Ok(reply(limit_status(&l), l.body()));
            }
            let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let store = state.store.read().unwrap().clone();
            return Ok(match writes {
                Writes::Scope => match post_facts(&store, &scope, &who, &args).await {
                    Ok(ids) => reply(
                        StatusCode::OK,
                        json!({"committed": ids.len(), "fact_ids": ids}),
                    ),
                    Err(e) => match e.downcast_ref::<ToolError>() {
                        Some(m) if m.0.starts_with("no episode") => {
                            reply(StatusCode::NOT_FOUND, json!({"error": m.0}))
                        }
                        Some(m) => reply(StatusCode::BAD_REQUEST, json!({"error": m.0})),
                        None => {
                            eprintln!("facts failed: {e:#}");
                            crate::report::failure("facts", &e);
                            reply(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                json!({"error": "facts failed"}),
                            )
                        }
                    },
                },
                _ => reply(
                    StatusCode::FORBIDDEN,
                    json!({"error": "this memory is written through a queue: post facts to it there"}),
                ),
            });
        }
        if close_route {
            let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let store = state.store.read().unwrap().clone();
            return Ok(match writes {
                Writes::Scope => match close(&state, &store, &scope, &who, &args).await {
                    Ok((fact, ep)) => {
                        reply(StatusCode::OK, json!({"closed": fact, "episode_id": ep}))
                    }
                    Err(e) => match e.downcast_ref::<ToolError>() {
                        Some(m) if m.0.starts_with("no fact") => {
                            reply(StatusCode::NOT_FOUND, json!({"error": m.0}))
                        }
                        Some(m) => reply(StatusCode::BAD_REQUEST, json!({"error": m.0})),
                        None => {
                            eprintln!("close failed: {e:#}");
                            crate::report::failure("close", &e);
                            reply(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                json!({"error": "close failed"}),
                            )
                        }
                    },
                },
                _ => reply(
                    StatusCode::FORBIDDEN,
                    json!({"error": "this memory is written through a queue: nothing to close here"}),
                ),
            });
        }
        if forget_route {
            let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let store = state.store.read().unwrap().clone();
            let eid = args["episode_id"].as_str().unwrap_or_default();
            return Ok(match writes {
                Writes::Scope => match forget(&state, &store, &scope, &who, eid).await {
                    Ok(_) => reply(StatusCode::OK, json!({"forgotten": eid})),
                    Err(e) => match e.downcast_ref::<ToolError>() {
                        Some(m) if eid.trim().is_empty() => {
                            reply(StatusCode::BAD_REQUEST, json!({"error": m.0}))
                        }
                        Some(m) => reply(StatusCode::NOT_FOUND, json!({"error": m.0})),
                        None => {
                            eprintln!("forget failed: {e:#}");
                            crate::report::failure("forget", &e);
                            reply(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                json!({"error": "forget failed"}),
                            )
                        }
                    },
                },
                _ => reply(
                    StatusCode::FORBIDDEN,
                    json!({"error": "this memory is written through a queue: nothing to forget here"}),
                ),
            });
        }
        // A turn remembered is new memory: it stops with ingestion, and past its org's expiry (`crate::limits`).
        if let Some(r) = stopped(&state, "ingest") {
            return Ok(r);
        }
        if let Some(l) = crate::limits::write_gate(scope.org_name()) {
            return Ok(reply(limit_status(&l), l.body()));
        }
        if learn_route {
            let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let store = state.store.read().unwrap().clone();
            return Ok(match writes {
                Writes::Scope => match learn::add(&state, &store, &scope, &who, &args).await {
                    Ok(v) => {
                        // A part of a recording on its way is no turn: the recording is, once it is all here.
                        let only_parts = ["added", "refused", "transcribing"]
                            .iter()
                            .all(|k| v[*k].as_array().is_none_or(|a| a.is_empty()));
                        if !only_parts {
                            crate::usage::METER.op(crate::usage::Op::Turn, who.user());
                        }
                        reply(StatusCode::OK, v)
                    }
                    Err(ref e) if let Some(l) = crate::limits::LimitReached::of(e) => {
                        reply(limit_status(l), l.body())
                    }
                    Err(ref e)
                        if let Some(c) = e.downcast_ref::<crate::workspace::CapReached>() =>
                    {
                        reply(
                            StatusCode::FORBIDDEN,
                            json!({"error": c.0, "cap_reached": true}),
                        )
                    }
                    Err(e) => match e.downcast_ref::<ToolError>() {
                        Some(m) => reply(StatusCode::BAD_REQUEST, json!({"error": m.0})),
                        None => {
                            eprintln!("learn failed: {e:#}");
                            crate::report::failure("learn", &e);
                            reply(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                json!({"error": "learn failed"}),
                            )
                        }
                    },
                },
                _ => reply(
                    StatusCode::FORBIDDEN,
                    json!({"error": "this memory is written through a queue: what it learns comes at the next ingest, so remember it there"}),
                ),
            });
        }
        let args: Value = match serde_json::from_slice(&body) {
            Ok(v @ Value::Object(_)) => v,
            _ => {
                return Ok(reply(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "body is a JSON object: {source, body, acl?}"}),
                ));
            }
        };
        let store = state.store.read().unwrap().clone();
        let done = match writes {
            Writes::Inbox => remember(&state, &who, &args)
                .await
                .map(|m| json!({"queued": true, "message": m})),
            _ => commit_remembered(&state, &store, &scope, &who, &args)
                .await
                .map(|(id, readers)| {
                    json!({"episode_id": id, "scope": scope.to_string(), "readers": readers})
                }),
        };
        return Ok(match done {
            Ok(v) => {
                crate::usage::METER.op(crate::usage::Op::Turn, who.user());
                reply(StatusCode::OK, v)
            }
            Err(ref e) if let Some(l) = crate::limits::LimitReached::of(e) => {
                reply(limit_status(l), l.body())
            }
            Err(ref e) if let Some(c) = e.downcast_ref::<crate::workspace::CapReached>() => reply(
                StatusCode::FORBIDDEN,
                json!({"error": c.0, "cap_reached": true}),
            ),
            Err(e) => match e.downcast_ref::<ToolError>() {
                Some(m) => reply(StatusCode::BAD_REQUEST, json!({"error": m.0})),
                None => {
                    eprintln!("remember failed: {e:#}");
                    crate::report::failure("remember", &e);
                    reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "remember failed"}),
                    )
                }
            },
        });
    }
    // A session's start from a caller this server last counted at the day's most entries is refused here, before the
    // request pins or reads anything: a hook at the cap tries again at each prompt, and each try cost seconds.
    let store = state.store.read().unwrap().clone();
    if let Some(who) = &who
        && let Some(r) = capped_start(&store, &scope, who, &path, &body)
    {
        return Ok(r);
    }
    // A read of main that only reads (Studio's browse ops, Home among them, and advice: `/advice` and MCP's or the
    // hook's `get_advice`) is served main's last state past a quote, closure or decision written since, from its pin
    // to its answer ([`crate::lagging_past_endings`]): none takes away what a reader may read, and on a busy memory
    // one lands every minute or so, each a build the read would wait seconds for. A session's start, which writes,
    // and every write, forget and read of what was just written are served as before.
    let advice_call = !internal
        && path == "/mcp"
        && tool_call(&body).is_some_and(|(p, _)| p == audit::mcp_path("get_advice"));
    if view.is_main() && (browse || advice_route || advice_call) {
        crate::lag_past_endings_here();
        crate::phases::mark("reads past endings");
    }
    // Studio's Home on main, answered at once from the asker's kept answer where memory lost nothing since it was
    // worked out ([`home::at_once`]), before anything is pinned: a pin may wait seconds for a build of main. Only a
    // caller who may read, as the read routes below check; else, or with none kept, it goes on as any read.
    if browse
        && view.is_main()
        && via.may_read()
        && home::asked(&path, &body)
        && let Some(who) = &who
    {
        let every_session = every_session(&store, &scope, who, &via, superuser).await;
        let reader = crate::browse::Reader { who, every_session };
        let req: Value = serde_json::from_slice(&body).unwrap_or_default();
        if let Some(v) = Box::pin(home::at_once(
            &state, &store, &scope, reader, &via, superuser, &req,
        ))
        .await
        {
            record_use(&state, Some(who), &via, &scope, route, false).await;
            crate::usage::METER.op(crate::usage::Op::Read, who.user());
            return Ok(reply(StatusCode::OK, v));
        }
    }
    // What the request reads: the selected branch, pinned to the selected workspace snapshot if any.
    let pinning =
        crate::workspace::read_session(&store, &scope, view.branch.as_deref(), view.at.as_deref());
    // Home on main answers from what was worked out ahead: its pin, only checked against that, doesn't wait for a
    // build or a table read for this server's own writes, as it doesn't for another's ([`crate::behind_own_writes`]).
    // It pins again (as here, without that) when it works its parts out itself.
    let home_on_main = view.is_main() && home::asked(&path, &body);
    let pinning = crate::behind_own_writes(home_on_main, pinning);
    // A session's start from a caller not counted at the cap here: their entries are counted beside the pin, and one
    // at the cap is refused as soon as that count says so, without waiting for the pin (a new server's first count
    // of them, or another server's writes since). The start counts them first thing anyway, so it waits for the
    // count either way, and its own count then reads the log this one loaded.
    let pinned = match &who {
        Some(who) if a_start(&path, &body) => {
            let counting = crate::qa_log::count_entries(&store, &scope, who.user(), Instant::now());
            let (mut pinning, mut counting) = (Box::pin(pinning), Box::pin(counting));
            let (mut counted, mut pinned) = (false, None);
            while !counted || pinned.is_none() {
                tokio::select! {
                    c = &mut counting, if !counted => {
                        counted = true;
                        if let Err(e) = c {
                            eprintln!("counting {}'s entries in {scope} failed: {e:#}", who.user());
                        }
                        if let Some(r) = capped_start(&store, &scope, who, &path, &body) {
                            return Ok(r);
                        }
                    }
                    s = &mut pinning, if pinned.is_none() => pinned = Some(s),
                }
            }
            pinned.expect("pinned")
        }
        _ => pinning.await,
    };
    let session = match pinned {
        Ok(s) => {
            crate::phases::mark("pinned");
            s
        }
        Err(e) => {
            eprintln!("refused {path}: {e:#} (app {app})");
            return Ok(reply(
                StatusCode::BAD_REQUEST,
                json!({"error": e.to_string()}),
            ));
        }
    };
    if path == "/mcp" {
        let Some(who) = who else {
            return Ok(reply(StatusCode::NOT_FOUND, json!({"error": "not here"})));
        };
        let writes = writes_for(
            &state,
            &via,
            &scope,
            sel_org.as_deref(),
            sel_team.as_deref(),
        );
        // A branch or snapshot is read-only: no tool writes there.
        let writes = if view.is_main() { writes } else { Writes::No };
        // A key's or a person's use is recorded only for a call `mcp` will run, never one it refuses (as its
        // dispatch does): an ingest key writes only through remember_memory; forget_memory and close_memory read
        // the memory they change, in the scope itself rather than an inbox; a session opens where the memory is
        // written (a held key's in its held queue), and ends there for whoever may write or is held; and runs,
        // rewards, grades and answers are recorded there by anyone but a viewer.
        if let Some((path, write)) = tool_call(&body)
            && (via.may_read() || path == "/mcp remember_memory")
            && match (path, write) {
                (_, false) => true,
                ("/mcp remember_memory", true) => via.may_write() && writes != Writes::No,
                ("/mcp start_session", true) => writes == Writes::Scope,
                ("/mcp end_session", true) => {
                    writes == Writes::Scope && (via.may_write() || via.held.is_some())
                }
                (
                    "/mcp record_run"
                    | "/mcp reward_run"
                    | "/mcp feedback_memory"
                    | "/mcp log_answer",
                    true,
                ) => writes == Writes::Scope && !via.read_only,
                (_, true) => via.may_write() && writes == Writes::Scope,
            }
        {
            record_use(&state, Some(&who), &via, &scope, path, write).await;
        }
        // search_memory and get_episode also read the scopes this one's `reads` setting names.
        let reads = match tool_call(&body) {
            Some(("/mcp search_memory" | "/mcp get_episode", _)) => {
                let r = Reads::of(&state, &store, session).await;
                crate::phases::mark("reads");
                r
            }
            _ => Reads::alone(session),
        };
        // Studio's advice list (`list_advice`) on main, noted beside its reader as the advice list it shares its kept
        // answer with (`/advice/list`), so a new server works it out for them before it is ready.
        if view.is_main()
            && let Ok(r) = serde_json::from_slice::<Value>(&body)
            && r["method"] == "tools/call"
            && r["params"]["name"] == "list_advice"
        {
            let q = json!({"op": "advice", "space": r["params"]["arguments"]["space"]});
            home_readers::read(&state, &scope, &who, &via, superuser, &q, None);
        }
        let began = Instant::now();
        let answer = mcp(
            &state,
            &reads,
            &who,
            (writes, &via),
            (view.as_of.as_deref(), view.browser, view.hooked),
            (acting.is_some(), &app, hook),
            &body,
        )
        .await;
        advice_calls::mcp_call(
            &state.metrics,
            scope.org_name(),
            who.user(),
            &app,
            if hook { "/mcp/hook" } else { "/mcp" },
            &body,
            answer.as_ref(),
            began.elapsed(),
        );
        // A tool that read memory and answered: who read what is audited (`audit::Kind::Read`).
        if let (Some(v), Some((path, _))) = (&answer, tool_call(&body))
            && !NO_READ_ROW.contains(&path)
            && v["error"].is_null()
            && v["result"]["isError"] != true
        {
            audit_read(&state, Some(&who), &via, &scope, path, &reads).await;
            // And what it served, so a note its caller writes next can be told an echo (`crate::echo`).
            crate::echo::note(&scope, who.user(), &reads.took().1);
            // And which facts, to check against how the session went (`crate::served_checks`).
            crate::served_checks::note(&scope, who.user(), &reads.served_facts());
        }
        // A start refused at a most a day says when one more fits, as the next start (refused before it reads) will.
        if answer
            .as_ref()
            .is_some_and(|v| v["result"]["isError"] == true)
            && let Some(r) = capped_start(&store, &scope, &who, "/mcp", &body)
        {
            return Ok(r);
        }
        return Ok(match answer {
            Some(v) => reply(StatusCode::OK, v),
            None => reply(StatusCode::ACCEPTED, json!({})), // a notification: nothing to answer
        });
    }
    // `/search`, `/query`, `/episode` and `/browse` all read: an ingest key gets none of them. The one exception is
    // the org's connector's own work on `/skills/review` (the revisions it opens pull requests for, and what came of
    // them), which that route checks is the org's own ingest key's.
    let connector_op = skill_review_route
        && serde_json::from_slice::<Value>(&body)
            .ok()
            .is_some_and(|v| matches!(v["op"].as_str(), Some("connector_list" | "pr")));
    if !via.may_read() && !connector_op {
        let who = who.as_ref().map_or("-", |w| w.user());
        eprintln!("refused {path} for {who}: an ingest key (app {app})");
        let mine = member_org(&state, None, &via, None).await;
        refused(mine, who, 403, audit::Reason::IngestRead);
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({"error": format!("{who} is an ingest key: it writes memory, it doesn't read it")}),
        ));
    }
    record_use(&state, who.as_ref(), &via, &scope, route, false).await;
    if agent_route {
        let who = who.expect("public port");
        let ask = match serde_json::from_slice::<Value>(&body)
            .map_err(|_| "body is a JSON object: {question, tools}".to_string())
            .and_then(|v| agent_run::Ask::parse(&v))
        {
            Ok(a) => a,
            Err(e) => return Ok(reply(StatusCode::BAD_REQUEST, json!({"error": e}))),
        };
        // A run asks a model on the server's account, as ask_memory does: stopped with asking, and metered as one.
        if let Some(why) = stopped_why(&state, "ask") {
            return Ok(reply(StatusCode::TOO_MANY_REQUESTS, json!({"error": why})));
        }
        // And past its org's month's model allowance or its expiry (`crate::limits`).
        if let Some(l) = crate::limits::model_gate(scope.org_name()) {
            return Ok(reply(limit_status(&l), l.body()));
        }
        crate::usage::METER.op(crate::usage::Op::Ask { byok: state.byok }, who.user());
        // Its tools read the scopes this one's `reads` setting names, as search_memory and get_episode do.
        let reads = Reads::of(&state, &store, session).await;
        // Streamed: the reply starts now, and the run's events are its body (`agent_run::Streamed`).
        if ask.stream {
            let events = agent_run::start(state.clone(), reads, who.clone(), via.clone(), ask);
            let mut r = Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/x-ndjson")
                // A proxy in front passes each line on as it comes: nginx doesn't buffer it, a CDN doesn't
                // compress it whole.
                .header("cache-control", "no-cache, no-transform")
                .header("x-accel-buffering", "no")
                .body(Full::new(Bytes::new()))
                .unwrap();
            r.extensions_mut().insert(events);
            return Ok(r);
        }
        // Boxed: the run's future is large, and inline it would grow the handler's for every request.
        return Ok(
            match Box::pin(agent_run::run(&state, &reads, &who, &via, ask, None)).await {
                Ok(v) => reply(StatusCode::OK, v),
                Err(e) => match e.downcast_ref::<ToolError>() {
                    Some(m) => reply(StatusCode::SERVICE_UNAVAILABLE, json!({"error": m.0})),
                    None => {
                        eprintln!("agent run failed: {e:#}");
                        crate::report::failure("agent run", &e);
                        reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": "agent run failed"}),
                        )
                    }
                },
            },
        );
    }
    if index_notes_route {
        let who = who.expect("public port");
        let ask = match serde_json::from_slice::<Value>(&body)
            .map_err(|_| "body is a JSON object: {items, model?}".to_string())
            .and_then(|v| index_notes::Ask::parse(&v))
        {
            Ok(a) => a,
            Err(e) => return Ok(reply(StatusCode::BAD_REQUEST, json!({"error": e}))),
        };
        // Notes asked of the server's own model account: stopped and metered as an ask is, past the org's month's
        // model allowance refused, and a person's calls a day held to a most.
        if let Some(why) = stopped_why(&state, "ask") {
            return Ok(reply(StatusCode::TOO_MANY_REQUESTS, json!({"error": why})));
        }
        if let Some(l) = crate::limits::model_gate(scope.org_name()) {
            return Ok(reply(limit_status(&l), l.body()));
        }
        if let Err(why) = index_notes::take(&who) {
            return Ok(reply(StatusCode::TOO_MANY_REQUESTS, json!({"error": why})));
        }
        crate::usage::METER.op(crate::usage::Op::Ask { byok: state.byok }, who.user());
        return Ok(match Box::pin(index_notes::run(ask)).await {
            Ok(v) => reply(StatusCode::OK, v),
            Err(e) => match e.downcast_ref::<ToolError>() {
                Some(m) => reply(StatusCode::SERVICE_UNAVAILABLE, json!({"error": m.0})),
                None => {
                    eprintln!("index notes failed: {e:#}");
                    reply(
                        StatusCode::BAD_GATEWAY,
                        json!({"error": "the notes couldn't be written"}),
                    )
                }
            },
        });
    }
    if runs_route {
        let who = who.expect("public port");
        let writes = writes_for(
            &state,
            &via,
            &scope,
            sel_org.as_deref(),
            sel_team.as_deref(),
        );
        if !via.may_read() || writes != Writes::Scope || !view.is_main() {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": format!("runs on {scope} aren't recorded here: record them where its memory is read and written, on main")}),
            ));
        }
        // A viewer records and grades nothing: not even a run of theirs from before they were one.
        if via.read_only {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": reads_only_why(&who, &via, None)}),
            ));
        }
        let store = state.store.read().unwrap().clone();
        let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        // Graded runs imported as the org's (`{import: "<label>", runs: [...]}`), by its admin.
        if path == "/runs" && !args["import"].is_null() {
            let caller = (&who, &via, superuser, acting.is_some());
            return Ok(Box::pin(import_answer(&state, &store, &scope, caller, &args)).await);
        }
        // A batch (`{runs: [...]}`, `{rewards: [...]}`) answers with every id, in order; one, with its id.
        let ids = |r: Result<Vec<String>>| r.map(|ids| json!({"run_ids": ids}));
        let one = |r: Result<String>| r.map(|id| json!({"run_id": id}));
        let done = match (path.as_str(), &args["runs"], &args["rewards"]) {
            ("/runs/reward", _, Value::Null) => {
                one(crate::runs::reward(&store, &scope, &who, &args).await)
            }
            ("/runs/reward", _, batch) => match batch_of(batch, "rewards") {
                Ok(b) => ids(crate::runs::reward_many(&store, &scope, &who, b).await),
                Err(e) => Err(e),
            },
            (_, Value::Null, _) => one(record_run(&state, &store, &scope, &who, &via, &args).await),
            (_, batch, _) => match batch_of(batch, "runs") {
                Ok(b) => ids(record_runs(&state, &store, &scope, &who, &via, b).await),
                Err(e) => Err(e),
            },
        };
        return Ok(match done {
            Ok(v) => reply(StatusCode::OK, v),
            Err(e) => match e.downcast_ref::<crate::runs::Refused>() {
                Some(r) if r.0.starts_with("a run is a person's:") => {
                    reply(StatusCode::FORBIDDEN, json!({"error": r.to_string()}))
                }
                // A recorder key rewards only what the member it acts for recorded: whether the run is
                // someone else's or isn't there, it may not.
                Some(r)
                    if acting.is_some()
                        && r.reason().starts_with("no run or session")
                        && path == "/runs/reward" =>
                {
                    reply(StatusCode::FORBIDDEN, json!({"error": r.to_string()}))
                }
                Some(r)
                    if r.reason().starts_with("no run")
                        || r.reason().starts_with("not facts you can read") =>
                {
                    reply(StatusCode::NOT_FOUND, json!({"error": r.to_string()}))
                }
                Some(r) => reply(StatusCode::BAD_REQUEST, json!({"error": r.to_string()})),
                None => {
                    eprintln!("runs failed: {e:#}");
                    crate::report::failure("runs", &e);
                    reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "runs failed"}),
                    )
                }
            },
        });
    }
    if traces_route {
        let who = who.expect("public port");
        let writes = writes_for(
            &state,
            &via,
            &scope,
            sel_org.as_deref(),
            sel_team.as_deref(),
        );
        if !via.may_write() || writes != Writes::Scope || !view.is_main() {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": format!("advice traces on {scope} aren't kept here: keep them where its memory is written, on main")}),
            ));
        }
        let store = state.store.read().unwrap().clone();
        let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let done = match own_acl(&state, &who, &via, "advice trace") {
            Ok(acl) => {
                crate::advice_traces::keep(&store, &scope, &who, &acl, &provenance(&who, ""), &args)
                    .await
            }
            Err(e) => Err(e),
        };
        return Ok(match done {
            Ok(v) => reply(StatusCode::OK, v),
            Err(e) if e.downcast_ref::<crate::advice_traces::Limited>().is_some() => reply(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error": e.to_string()}),
            ),
            Err(e) => match (
                e.downcast_ref::<crate::advice_traces::Refused>(),
                e.downcast_ref::<crate::runs::Refused>(),
            ) {
                (Some(r), _) => reply(StatusCode::BAD_REQUEST, json!({"error": r.to_string()})),
                (_, Some(r)) => reply(StatusCode::FORBIDDEN, json!({"error": r.to_string()})),
                _ if memstore_core::retry::is_throttled(&e) => {
                    eprintln!("advice traces throttled: {e:#}");
                    crate::report::failure("advice_traces", &e);
                    throttled_reply(&e)
                }
                _ => {
                    eprintln!("advice traces failed: {e:#}");
                    crate::report::failure("advice_traces", &e);
                    reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "advice traces failed"}),
                    )
                }
            },
        });
    }
    if digest_route {
        let who = who.expect("public port");
        let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        return Ok(
            match digest_preview(&state, &scope, &who, &via, superuser, &args).await {
                Ok(v) => reply(StatusCode::OK, v),
                Err(e) => match e.downcast_ref::<crate::people::directory::Refused>() {
                    Some(r) => reply(StatusCode::FORBIDDEN, json!({"error": r.0.clone()})),
                    None => reply(StatusCode::BAD_REQUEST, json!({"error": format!("{e:#}")})),
                },
            },
        );
    }
    if seed_route {
        let who = who.expect("public port");
        let writes = writes_for(
            &state,
            &via,
            &scope,
            sel_org.as_deref(),
            sel_team.as_deref(),
        );
        if !via.may_write() || writes != Writes::Scope || !view.is_main() {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": format!("a repository's material isn't kept on {scope} here: keep it where its memory is written, on main")}),
            ));
        }
        let store = state.store.read().unwrap().clone();
        let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        // Where no notes can be written or served, nothing is kept: it would serve no advice. Said to whoever asks,
        // first.
        if let Some(why) = crate::repo_advice::why_not() {
            return Ok(reply(StatusCode::OK, json!({"advises": false, "why": why})));
        }
        if args["check"].as_bool() == Some(true) {
            return Ok(reply(StatusCode::OK, json!({"advises": true})));
        }
        let acl = match own_acl(&state, &who, &via, "repository's material") {
            Ok(acl) => acl,
            Err(e) => {
                return Ok(reply(
                    StatusCode::FORBIDDEN,
                    json!({"error": e.to_string()}),
                ));
            }
        };
        let done =
            crate::repo_advice::keep(&store, &scope, &who, &acl, &provenance(&who, ""), &args)
                .await;
        return Ok(match done {
            Ok(kept) => {
                // Written again only when a doc changed or several pull requests are new, or where the repository has
                // no notes yet (an earlier write failed); in the background, after the answer: a learning model's call takes a minute or more.
                let space = crate::repo_advice::space_for(&who);
                let has = crate::advice::seeded_repos(&store, &scope, &space, &acl)
                    .await
                    .map(|r| r.contains(&kept.repo))
                    .unwrap_or(false);
                let writing = match crate::extract::Extractor::advice_from_env() {
                    Ok(Some(cx)) if !kept.sources.is_empty() && (kept.rewrite || !has) => {
                        state.background(
                            "repo_advice",
                            crate::log_org::with(
                                scope.org_name(),
                                crate::repo_advice::write_notes(
                                    store.clone(),
                                    scope.clone(),
                                    who.clone(),
                                    acl,
                                    kept.repo.clone(),
                                    kept.sources.clone(),
                                    cx,
                                ),
                            ),
                        );
                        true
                    }
                    _ => false,
                };
                reply(StatusCode::OK, crate::repo_advice::answer(&kept, writing))
            }
            Err(e) if e.downcast_ref::<crate::repo_advice::Limited>().is_some() => reply(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error": e.to_string()}),
            ),
            Err(e) => match (
                e.downcast_ref::<crate::repo_advice::Refused>(),
                e.downcast_ref::<crate::runs::Refused>(),
            ) {
                (Some(r), _) => reply(StatusCode::BAD_REQUEST, json!({"error": r.to_string()})),
                (_, Some(r)) => reply(StatusCode::FORBIDDEN, json!({"error": r.to_string()})),
                _ => {
                    eprintln!("repository advice failed: {e:#}");
                    crate::report::failure("repo_advice", &e);
                    reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "repository advice failed"}),
                    )
                }
            },
        });
    }
    if transcripts_route {
        let who = who.expect("public port");
        let store = state.store.read().unwrap().clone();
        // Off, it says so to whoever asks, before anything else: a hook that may keep none here (a service key, a
        // reader, a session's branch) is told they're off and stops asking for a while, not refused at every turn.
        match crate::transcripts::kept_in(&store, &scope).await {
            Ok(true) => {}
            Ok(false) => {
                return Ok(reply(StatusCode::OK, json!({"kept": false, "off": true})));
            }
            Err(e) => {
                eprintln!("transcripts failed: {e:#}");
                crate::report::failure("transcripts", &e);
                return Ok(reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "transcripts failed"}),
                ));
            }
        }
        let writes = writes_for(
            &state,
            &via,
            &scope,
            sel_org.as_deref(),
            sel_team.as_deref(),
        );
        if !via.may_write() || writes != Writes::Scope || !view.is_main() {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": format!("transcripts on {scope} aren't kept here: keep them where its memory is written, on main")}),
            ));
        }
        let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let done = match own_acl(&state, &who, &via, "transcript") {
            Ok(acl) => {
                crate::transcripts::keep(&store, &scope, &who, &acl, &provenance(&who, ""), &args)
                    .await
            }
            Err(e) => Err(e),
        };
        return Ok(match done {
            Ok(v) => reply(StatusCode::OK, v),
            Err(e) => match (
                e.downcast_ref::<crate::transcripts::Refused>(),
                e.downcast_ref::<crate::runs::Refused>(),
            ) {
                (Some(r), _) => reply(StatusCode::BAD_REQUEST, json!({"error": r.to_string()})),
                (_, Some(r)) => reply(StatusCode::FORBIDDEN, json!({"error": r.to_string()})),
                _ => {
                    eprintln!("transcripts failed: {e:#}");
                    crate::report::failure("transcripts", &e);
                    reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "transcripts failed"}),
                    )
                }
            },
        });
    }
    if sessions_route {
        let who = who.expect("public port");
        let writes = writes_for(
            &state,
            &via,
            &scope,
            sel_org.as_deref(),
            sel_team.as_deref(),
        );
        if !via.may_read() || writes != Writes::Scope || !view.is_main() {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": format!("sessions on {scope} aren't kept here: keep them where its memory is read and written, on main")}),
            ));
        }
        // A held key's sessions are held (`held`): opened outside the memory, their ends kept for approval.
        if let Some(app) = via.held.as_deref()
            && matches!(path.as_str(), "/sessions" | "/sessions/end")
        {
            let store = state.store.read().unwrap().clone();
            let args = said_redacted(serde_json::from_slice(&body).unwrap_or(Value::Null));
            let done = match path.as_str() {
                "/sessions/end" => held::end(&state, &store, &who, &via, app, &args).await,
                _ => {
                    held::start(
                        &state,
                        &session,
                        &store,
                        &scope,
                        &who,
                        &via,
                        app,
                        &args,
                        offers_advice(&Listed::from_env()),
                    )
                    .await
                }
            };
            return Ok(match done {
                Ok(v) => reply(StatusCode::OK, v),
                Err(e) => match e.downcast_ref::<ToolError>() {
                    Some(m) => reply(StatusCode::BAD_REQUEST, json!({"error": m.0})),
                    None => {
                        eprintln!("held {path} failed: {e:#}");
                        reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": "the session couldn't be held"}),
                        )
                    }
                },
            });
        }
        if (path == "/sessions/end" || path == "/sessions/prs") && !via.may_write() {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": reads_only_why(&who, &via, None)}),
            ));
        }
        let store = state.store.read().unwrap().clone();
        let mut args = said_redacted(serde_json::from_slice(&body).unwrap_or(Value::Null));
        // When a session happened, and what it used, are the hook client's to say, here as over MCP: anyone else's end
        // is dated when it ends, and says nothing of its cost.
        if !advice_calls::from_hook(&app)
            && let Some(o) = args.as_object_mut()
        {
            o.remove("occurred_at");
            o.remove("usage");
        }
        let began = Instant::now();
        let done = match path.as_str() {
            "/sessions/end" => end_session(&state, &store, &scope, &who, &via, &args).await,
            // What became of a PR, for the caller's sessions that opened or pushed to it.
            "/sessions/prs" => crate::sessions::pr_event(&store, &scope, &who, &args).await,
            _ => match start_session(&state, &session, &store, &who, &via, &args, false).await {
                Ok((l, served)) => {
                    // The scripts its task's API has (`crate::advice_scripts`), after its advice.
                    let context = args["context"].as_str().unwrap_or_default();
                    let extra = Addenda {
                        scripts: crate::advice_scripts::served(
                            &session,
                            &store,
                            &who,
                            context,
                            None,
                            Some(&l.answer_id),
                        )
                        .await,
                        ..Default::default()
                    };
                    let mut v =
                        with_leads(served_json(&served), &extra, args["max_chars"].as_u64());
                    v["session_id"] = json!(l.answer_id);
                    let recent =
                        crate::sessions::recent(&store, &scope, who.user(), &l.answer_id).await;
                    if !recent.is_empty() {
                        v["your_recent_sessions"] = Value::Array(recent);
                    }
                    Ok(v)
                }
                Err(e) => Err(e),
            },
        };
        if path == "/sessions" {
            let text = done.as_ref().map(Value::to_string).map_err(|_| ());
            advice_calls::log(
                scope.org_name(),
                who.user(),
                &app,
                "/sessions",
                done.as_ref().ok().and_then(|v| v["session_id"].as_str()),
                "start",
                advice_calls::outcome(text.as_deref().map_err(|_| ())),
                began.elapsed(),
            );
        }
        return Ok(match done {
            Ok(v) => reply(StatusCode::OK, v),
            // A start past the day's most says when one more fits, as the next start (refused before it reads) will.
            Err(_)
                if path == "/sessions"
                    && let Some(r) = capped_start(&store, &scope, &who, &path, &body) =>
            {
                r
            }
            Err(e) => sessions_reply(e),
        });
    }
    if feedback_route {
        let who = who.expect("public port");
        // A viewer votes on nothing.
        if via.read_only {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": reads_only_why(&who, &via, None)}),
            ));
        }
        let writes = writes_for(
            &state,
            &via,
            &scope,
            sel_org.as_deref(),
            sel_team.as_deref(),
        );
        if !via.may_read() || writes != Writes::Scope || !view.is_main() {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": format!("feedback on {scope} isn't taken here: give it where its memory is read and written, on main")}),
            ));
        }
        // Feedback is kept memory too: an expired org takes none until it is renewed.
        if let Some(l) = crate::limits::write_gate(scope.org_name()) {
            return Ok(reply(limit_status(&l), l.body()));
        }
        let store = state.store.read().unwrap().clone();
        let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        return Ok(
            match crate::feedback::give(
                &store,
                &scope,
                &who,
                via.is_person() || state.fixed(),
                &args,
            )
            .await
            {
                Ok(id) => reply(StatusCode::OK, json!({"fact_id": id})),
                Err(e) => match e.downcast_ref::<crate::feedback::Refused>() {
                    Some(r) if r.0.starts_with("no fact") || r.0.starts_with("no skill") => {
                        reply(StatusCode::NOT_FOUND, json!({"error": r.to_string()}))
                    }
                    Some(r) if r.0.starts_with("feedback is a person's vote") => {
                        reply(StatusCode::FORBIDDEN, json!({"error": r.to_string()}))
                    }
                    Some(r) => reply(StatusCode::BAD_REQUEST, json!({"error": r.to_string()})),
                    None => {
                        eprintln!("feedback failed: {e:#}");
                        crate::report::failure("feedback", &e);
                        reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": "feedback failed"}),
                        )
                    }
                },
            },
        );
    }
    if log_route {
        let who = who.expect("public port");
        let writes = writes_for(
            &state,
            &via,
            &scope,
            sel_org.as_deref(),
            sel_team.as_deref(),
        );
        // A viewer's answers aren't logged: the log is the org's record of how its memory is used, and a viewer
        // adds nothing to it.
        if via.read_only {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": reads_only_why(&who, &via, None)}),
            ));
        }
        if !via.may_read() || writes != Writes::Scope || !view.is_main() {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": format!("answers to {scope} aren't logged here: log them where its memory is read and written, on main")}),
            ));
        }
        let store = state.store.read().unwrap().clone();
        let args: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        return Ok(
            match crate::qa_log::log(&store, &scope, &who, &args).await {
                Ok(id) => reply(StatusCode::OK, json!({"answer_id": id})),
                Err(e) => match e.downcast_ref::<crate::qa_log::Refused>() {
                    Some(r) => reply(StatusCode::BAD_REQUEST, json!({"error": r.to_string()})),
                    None => {
                        eprintln!("log_answer failed: {e:#}");
                        crate::report::failure("log_answer", &e);
                        reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": "log_answer failed"}),
                        )
                    }
                },
            },
        );
    }
    if advice_route {
        let who = who.expect("public port");
        let store = state.store.read().unwrap().clone();
        let mut args = said_redacted(serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null));
        // A held key's advice is a reader's, outside any session (`held`): nothing is routed into or kept of one.
        if via.held.is_some()
            && let Some(o) = args.as_object_mut()
        {
            o.remove("session_id");
            for k in advice_calls::HOOK_ONLY {
                o.remove(k);
            }
        }
        let args = args;
        let began = Instant::now();
        let logged = |answer: Result<&Value, ()>, session: Option<&str>| {
            let text = answer.map(Value::to_string);
            // An event's call is logged as one, as over MCP: a stop after every turn isn't an advice ask.
            let moment = match args["event"].is_null() {
                true => args["moment"].as_str().unwrap_or("prompt"),
                false => "event",
            };
            advice_calls::log(
                scope.org_name(),
                who.user(),
                &app,
                "/advice",
                session,
                moment,
                advice_calls::outcome(text.as_deref().map_err(|_| ())),
                began.elapsed(),
            );
        };
        // `files`: review checks keyed by the files a change touches (`crate::advice_files`), not a routed answer.
        if !args["files"].is_null() {
            return Ok(match advice_files(&session, &store, &who, &args).await {
                Ok(v) => reply(StatusCode::OK, v),
                Err(e) => match e
                    .downcast_ref::<ToolError>()
                    .map(|m| m.0.clone())
                    .or_else(|| {
                        e.downcast_ref::<crate::advice_regressions::NotReady>()
                            .map(|m| m.0.clone())
                    }) {
                    Some(m) => reply(StatusCode::SERVICE_UNAVAILABLE, json!({"error": m})),
                    None => match e.downcast_ref::<FilesAsked>() {
                        Some(m) => reply(StatusCode::BAD_REQUEST, json!({"error": m.0})),
                        None => {
                            eprintln!("advice by files failed: {e:#}");
                            crate::report::failure("advice_files", &e);
                            reply(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                json!({"error": "advice failed"}),
                            )
                        }
                    },
                },
            });
        }
        // `event` (`pre_tool`, `post_tool` or `stop`) in a session, as `get_advice`'s over MCP: an op from the note
        // the session was served, and its `conversation_so_far` kept. A stop only keeps it, with no model call,
        // and the session's end at idle takes it as the transcript.
        if !args["event"].is_null() {
            let event = match crate::sessions::Event::parse(&args["event"]) {
                Ok(Some(e)) => e,
                Ok(None) => unreachable!("a non-null event"),
                Err(e) => {
                    return Ok(reply(
                        StatusCode::BAD_REQUEST,
                        json!({"error": e.to_string()}),
                    ));
                }
            };
            let Some(id) = args["session_id"]
                .as_str()
                .map(str::trim)
                .filter(|i| !i.is_empty())
            else {
                return Ok(reply(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "event needs session_id: the session it happened in"}),
                ));
            };
            let writes = writes_for(
                &state,
                &via,
                &scope,
                sel_org.as_deref(),
                sel_team.as_deref(),
            );
            if writes != Writes::Scope || !view.is_main() {
                return Ok(reply(
                    StatusCode::FORBIDDEN,
                    json!({"error": format!("sessions on {scope} aren't kept here: keep them where its memory is read and written, on main")}),
                ));
            }
            let fired = Box::pin(session_fire(
                &session,
                &store,
                (&who, &via),
                id,
                &event,
                args["conversation_so_far"].as_str(),
                crate::sessions::Part::of(&args),
                args["keep"].as_bool() != Some(false),
            ))
            .await
            .map(|f| json!(f));
            logged(fired.as_ref().map_err(|_| ()), Some(id));
            return Ok(match fired {
                Ok(f) => reply(StatusCode::OK, f),
                Err(e) if e.downcast_ref::<ToolError>().is_some() => reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": e.to_string()}),
                ),
                Err(e) => sessions_reply(e),
            });
        }
        let question = args["question"]
            .as_str()
            .map(|q| q.trim().to_string())
            .filter(|q| !q.is_empty());
        let Some(question) = question else {
            return Ok(reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "POST {question} (or {session_id, event}) to /advice"}),
            ));
        };
        // `max_chars` fits the answer to a caller's cap (a hook's context), leaving out what matters least first.
        let max_chars = args["max_chars"].as_u64().map(|n| n.max(500) as usize);
        // `format` (notes or checklist) chooses how this answer is written; the server's setting otherwise.
        let format = match args["format"].as_str() {
            None => crate::advice::Format::from_env(),
            Some(f) => match crate::advice::Format::parse(f) {
                Some(f) => f,
                None => {
                    return Ok(reply(
                        StatusCode::BAD_REQUEST,
                        json!({"error": "format is notes or checklist"}),
                    ));
                }
            },
        };
        // `procedures: true` serves a note with its linked procedures, false the note alone; the scope's
        // `advice_procedures` setting otherwise.
        let Ok(procedures) = advice_procedures(&args) else {
            return Ok(reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "procedures is true or false"}),
            ));
        };
        // `notes: false` serves the compiled procedures only, as if no note had been learned: an ablation, or a
        // holdout a caller keeps itself. Outside a session only: a session's arm decides what it is served.
        let notes = match &args["notes"] {
            Value::Null => true,
            Value::Bool(b) => *b,
            _ => {
                return Ok(reply(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "notes is true or false"}),
                ));
            }
        };
        if let Some(id) = args["session_id"]
            .as_str()
            .map(str::trim)
            .filter(|i| !i.is_empty())
        {
            if !notes {
                return Ok(reply(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "notes: false is for advice outside a session: a session's arm decides what it is served"}),
                ));
            }
            let writes = writes_for(
                &state,
                &via,
                &scope,
                sel_org.as_deref(),
                sel_team.as_deref(),
            );
            if !via.may_read() || writes != Writes::Scope || !view.is_main() {
                return Ok(reply(
                    StatusCode::FORBIDDEN,
                    json!({"error": format!("sessions on {scope} aren't kept here: keep them where its memory is read and written, on main")}),
                ));
            }
            let conversation = args["conversation_so_far"].as_str();
            let also = advice_reads(&state, &store, &session).await;
            let moment = match lookup_moment(&args) {
                "agent" => "prompt",
                m => m,
            };
            let (served, leads) = tokio::join!(
                crate::advice_lookups::traced(
                    moment,
                    session_advice(
                        &session,
                        &store,
                        (&who, &via),
                        id,
                        &question,
                        (conversation, conversation),
                        (format, max_chars, procedures),
                        (false, args["keep"].as_bool() != Some(false), false),
                        also.clone(),
                    )
                ),
                addenda(
                    &session,
                    &store,
                    &who,
                    &question,
                    (conversation, Some(id)),
                    &also
                ),
            );
            let served = served.map(|s| served_json(&s));
            logged(served.as_ref().map_err(|_| ()), Some(id));
            return Ok(match served {
                Ok(served) => {
                    let suggestions =
                        public_suggestions(&store, &scope, &who, Some(id), &args).await;
                    reply(
                        StatusCode::OK,
                        crate::public_capabilities::append_json(
                            with_leads(served, &leads, args["max_chars"].as_u64()),
                            suggestions,
                            &args,
                        ),
                    )
                }
                Err(e) if e.downcast_ref::<ToolError>().is_some() => reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": e.to_string()}),
                ),
                Err(e) => sessions_reply(e),
            });
        }
        let also = advice_reads(&state, &store, &session).await;
        let (found, leads) = tokio::join!(
            crate::advice_lookups::traced("outside", async {
                let found = advice(
                    &session,
                    &store,
                    &who,
                    &question,
                    (format, max_chars, procedures),
                    notes,
                    &also,
                    None,
                )
                .await;
                if let Ok(found) = &found {
                    crate::advice_lookups::outside(found.as_ref());
                }
                found
            }),
            async {
                // No scripts where the caller asked for no notes (an ablation, a holdout).
                let mut extra =
                    addenda(&session, &store, &who, &question, (None, None), &also).await;
                if !notes {
                    extra.scripts.clear();
                }
                extra
            },
        );
        let found = found.map(crate::advice::served);
        logged(found.as_ref().map_err(|_| ()), None);
        return Ok(match found {
            Ok(found) => {
                let suggestions = public_suggestions(&store, &scope, &who, None, &args).await;
                reply(
                    StatusCode::OK,
                    crate::public_capabilities::append_json(
                        with_leads(found, &leads, args["max_chars"].as_u64()),
                        suggestions,
                        &args,
                    ),
                )
            }
            Err(e) => match e.downcast_ref::<ToolError>() {
                Some(m) => reply(StatusCode::SERVICE_UNAVAILABLE, json!({"error": m.0})),
                None => {
                    eprintln!("advice failed: {e:#}");
                    crate::report::failure("advice", &e);
                    reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "advice failed"}),
                    )
                }
            },
        });
    }
    if skill_review_route {
        let who = who.expect("public port");
        let store = state.store.read().unwrap().clone();
        let args = serde_json::from_slice::<Value>(&body).unwrap_or_default();
        // Timed apart by its op and org (`memstore_studio_read_seconds`), as the Studio's other reads are.
        crate::phases::studio_read(
            match args["op"].as_str().unwrap_or("list") {
                "list" => "skills list",
                "get" => "skills get",
                "review" => "skills review",
                "import" => "skills import",
                "imported" => "skills imported",
                _ => "skills other",
            },
            scope.org_name().unwrap_or("-"),
        );
        // A review asks the learning model and writes a proposal: the memory's admins ask for one.
        let may_review = superuser
            || state.fixed()
            || (via.key.is_none()
                && match scope.org_name() {
                    Some(org) => Box::pin(crate::people::directory::Directory::load(&store))
                        .await
                        .is_ok_and(|d| d.is_admin(who.user(), &via, org)),
                    None => false,
                });
        // What happened after a skill was loaded is read where the scope learns advice from its sessions.
        let learns = crate::advice_loop::judging()
            && ((state.fixed() && scope == state.scope)
                || Box::pin(crate::people::directory::Directory::load(&store))
                    .await
                    .is_ok_and(|d| d.learns_advice(&scope)));
        // The Skills list on main, noted beside its reader so a new server works it out for them before it is ready.
        if view.is_main() && args["op"].as_str().unwrap_or("list") == "list" {
            let q = json!({"op": "skills_list", "origin": args["origin"], "proposed": args["proposed"]});
            home_readers::read(&state, &scope, &who, &via, superuser, &q, None);
        }
        // The org's connector (its own ingest key, the org's and no team's): it opens the pull requests, so it lists
        // what is to be opened and says what came of each; it reads nothing else here.
        let connector = via.key.as_ref().is_some_and(|k| {
            k.role == crate::people::directory::KeyRole::Ingest
                && k.team.is_none()
                && scope.org_name() == Some(k.org.as_str())
        });
        // A skill's page lists the sessions that used it: each person's, and everyone's to whoever reads every
        // session's on the advice page.
        let sees_all =
            args["op"] == "get" && every_session(&store, &scope, &who, &via, superuser).await;
        let caller = SkillCaller {
            may_review,
            keyed: via.key.is_some(),
            learns,
            connector,
            sees_all,
        };
        let done = skill_review_op(&store, &session, &scope, &who, &args, caller).await;
        return Ok(match done {
            Ok(v) => {
                crate::usage::METER.op(crate::usage::Op::Read, who.user());
                reply(StatusCode::OK, v)
            }
            Err(e) => match e.downcast_ref::<ToolError>() {
                Some(m) => reply(StatusCode::BAD_REQUEST, json!({"error": m.0})),
                None => {
                    eprintln!("repo skills failed: {e:#}");
                    crate::report::failure("repo skills", &e);
                    reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "repo skills failed"}),
                    )
                }
            },
        });
    }
    if learn_status {
        let who = who.expect("public port");
        let store = state.store.read().unwrap().clone();
        let args = serde_json::from_slice::<Value>(&body).unwrap_or_default();
        let receipt = learn::status(&state, &store, &session, &who, &args).await;
        return Ok(match receipt {
            Ok(v) => {
                crate::usage::METER.op(crate::usage::Op::Read, who.user());
                reply(StatusCode::OK, v)
            }
            Err(e) => match e.downcast_ref::<ToolError>() {
                Some(m) => reply(StatusCode::BAD_REQUEST, json!({"error": m.0})),
                None => {
                    eprintln!("learn status failed: {e:#}");
                    crate::report::failure("learn status", &e);
                    reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "learn status failed"}),
                    )
                }
            },
        });
    }
    if brief_route {
        let who = who.expect("public port");
        let store = state.store.read().unwrap().clone();
        let req = serde_json::from_slice::<Value>(&body).unwrap_or_default();
        let subject = req["subject"]
            .as_str()
            .map(String::from)
            .filter(|s| s.contains(':') && !s.trim().is_empty());
        let Some(subject) = subject else {
            return Ok(reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "POST {subject: \"deal:<id>\", refresh?: true} to /brief"}),
            ));
        };
        let refreshed = match episode_page::flag_arg(&req, "refresh") {
            true => Some(refresh_brief(&session, &store, &who, &subject).await),
            false => None,
        };
        // What the refresh wrote: the session was pinned before it (if it can't be pinned again, the brief is
        // served as of before).
        let session = match refreshed.is_some() && session.on_main_now() {
            true => store.pin(session.scope(), MAIN).await.unwrap_or(session),
            false => session,
        };
        return Ok(
            match crate::brief::brief(&session, &store, &who, &subject).await {
                Ok(mut v) => {
                    if let Some(r) = refreshed {
                        v["refresh"] = json!(r);
                    }
                    reply(StatusCode::OK, v)
                }
                Err(e) => {
                    eprintln!("brief failed: {e:#}");
                    crate::report::failure("brief", &e);
                    reply(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error": "brief failed"}),
                    )
                }
            },
        );
    }
    if browse {
        let who = who.expect("public port");
        let store = state.store.read().unwrap().clone();
        let mut req = match serde_json::from_slice::<Value>(&body) {
            Ok(v @ Value::Object(_)) => v,
            _ => {
                return Ok(reply(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "body is a JSON object: {op, path}"}),
                ));
            }
        };
        if let Some(op) = list_op {
            req["op"] = json!(op);
        }
        // Timed apart by its op and org (`memstore_studio_read_seconds`), now that it is signed in.
        crate::phases::studio_read(
            crate::browse::op_label(&req),
            scope.org_name().unwrap_or("-"),
        );
        // Which scopes there are to browse: every one in the catalog on the dev loop's server, else this one.
        if req["op"] == "scopes" {
            let scopes = if state.any_scope {
                match store.scopes().await {
                    Ok(s) => s.iter().map(|s| s.to_string()).collect(),
                    Err(e) => {
                        eprintln!("listing scopes failed: {e:#}");
                        crate::report::failure("listing scopes", &e);
                        return Ok(reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": "browse failed"}),
                        ));
                    }
                }
            } else {
                vec![scope.to_string()]
            };
            return Ok(reply(
                StatusCode::OK,
                json!({"scopes": scopes, "scope": scope.to_string()}),
            ));
        }
        let every_session = every_session(&store, &scope, &who, &via, superuser).await;
        let reader = crate::browse::Reader {
            who: &who,
            every_session,
        };
        // Studio's Home: its numbers in one request (`home`).
        if req["op"] == "home" {
            return Ok(
                match Box::pin(home::run(
                    &state, &store, &session, reader, &via, superuser, &req,
                ))
                .await
                {
                    Ok(v) => {
                        crate::usage::METER.op(crate::usage::Op::Read, who.user());
                        reply(StatusCode::OK, v)
                    }
                    Err(e) => {
                        eprintln!("home failed for {user}: {e:#}");
                        crate::report::failure("home", &e);
                        reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": "browse failed"}),
                        )
                    }
                },
            );
        }
        // A Studio read on main, noted beside its reader so a new server works it out for them before it is ready.
        if view.is_main() {
            let schema = session.schema();
            home_readers::read(
                &state,
                &scope,
                &who,
                &via,
                superuser,
                &req,
                schema.as_deref(),
            );
        }
        // Boxed: browse's future is large, and inline it would grow the handler's for every request.
        return Ok(
            match Box::pin(crate::browse::run(&store, &session, reader, &req)).await {
                Ok(v) => {
                    crate::usage::METER.op(crate::usage::Op::Read, who.user());
                    reply(StatusCode::OK, v)
                }
                Err(e) if e.is::<crate::browse::NotFound>() => {
                    reply(StatusCode::NOT_FOUND, json!({"error": e.to_string()}))
                }
                // A listing of everything, not started while memory is short (`crate::running::shed`).
                Err(e) if e.is::<crate::running::Shed>() => {
                    let mut r = reply(
                        StatusCode::TOO_MANY_REQUESTS,
                        json!({"error": e.to_string(), "retry_after_secs": crate::running::SHED_RETRY_SECS}),
                    );
                    r.headers_mut().insert(
                        hyper::header::RETRY_AFTER,
                        hyper::header::HeaderValue::from(crate::running::SHED_RETRY_SECS),
                    );
                    r
                }
                Err(e) => match e.downcast_ref::<crate::browse::BadRequest>() {
                    Some(b) => reply(StatusCode::BAD_REQUEST, json!({"error": b.0})),
                    None => {
                        eprintln!("browse failed for {user}: {e:#}");
                        crate::report::failure("browse", &e);
                        reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": "browse failed"}),
                        )
                    }
                },
            },
        );
    }
    let t0 = std::time::Instant::now();
    // `/search` and `/episode` also read the scopes this one's `reads` setting names.
    let reads = match path.as_str() {
        "/search" | "/episode" => Reads::of(&state, &store, session).await,
        _ => Reads::alone(session),
    };
    let _turn = match (path.as_str(), &who) {
        ("/search", Some(w)) => {
            embed_ahead(&body);
            Some(state.limiter.search(&search_lane(&state, w, &via)).await)
        }
        _ => None,
    };
    Ok(
        match search_rows(&state, &reads, who.as_ref(), &body, &path).await {
            Ok(v) => {
                audit_read(&state, who.as_ref(), &via, &scope, route, &reads).await;
                if let Some(w) = &who {
                    crate::echo::note(&scope, w.user(), &reads.took().1);
                    crate::served_checks::note(&scope, w.user(), &reads.served_facts());
                }
                let mut r = reply(StatusCode::OK, v);
                // server-side search time, for benchmarks that call through a tunnel
                r.headers_mut().insert(
                    "x-search-ms",
                    t0.elapsed().as_millis().to_string().parse().unwrap(),
                );
                r
            }
            Err(e) => {
                // Details stay in the service log; callers get a generic message.
                eprintln!("search failed for {user}: {e:#}");
                reply(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "bad request or search failed"}),
                )
            }
        },
    )
}

/// Whether a request names this machine: its `Host` (without the port) is 127.0.0.1, localhost or [::1],
/// and so is its `Origin`, if a browser sent one. A DNS-rebinding page keeps its own domain in both.
fn addressed_to_this_machine(headers: &hyper::HeaderMap) -> bool {
    let loopback = |host: &str| {
        let host = match host.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default(),
            None => host.split(':').next().unwrap_or_default(),
        };
        matches!(host, "127.0.0.1" | "localhost" | "::1")
    };
    let header = |name| headers.get(name).map(|v| v.to_str().unwrap_or("\u{0}"));
    let host_ok = header(hyper::header::HOST).is_some_and(loopback);
    let origin_ok = match header(hyper::header::ORIGIN) {
        None => true,
        Some(o) => o
            .strip_prefix("http://")
            .or_else(|| o.strip_prefix("https://"))
            .is_some_and(loopback),
    };
    host_ok && origin_ok
}

/// The base URL callers reach this server at, for sign-in discovery: `AMPUP_MEMORY_PUBLIC_URL`. Never a request's
/// `Host`, which whoever sends it sets. Required with token auth, but on a loopback address (`serve --local`),
/// where only this machine reaches the server: there it is `http://127.0.0.1:<port>`.
fn public_url(bind: &str, port: u16, token_auth: bool) -> Result<String> {
    if let Some(u) = std::env::var("AMPUP_MEMORY_PUBLIC_URL")
        .ok()
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
    {
        anyhow::ensure!(
            u.starts_with("https://") || u.starts_with("http://"),
            "AMPUP_MEMORY_PUBLIC_URL is the URL callers reach this server at, like https://memory.example.com"
        );
        return Ok(u);
    }
    let host = match bind {
        "127.0.0.1" | "localhost" => "127.0.0.1",
        "::1" | "[::1]" => "[::1]",
        _ => {
            anyhow::ensure!(
                !token_auth,
                "token auth needs AMPUP_MEMORY_PUBLIC_URL, the URL callers reach this server at (like \
                 https://memory.example.com): sign-in clients are told to sign in there, and without it the only \
                 other source is each request's Host header, which the caller sets. Only a server on a loopback \
                 address (AMPUP_MEMORY_SERVE_BIND=127.0.0.1) goes without it"
            );
            // Nothing is signed in to here: no caller is ever told this URL.
            "127.0.0.1"
        }
    };
    Ok(format!("http://{host}:{port}"))
}

/// The org and team a request selects: `x-memstore-org` / `x-memstore-team` headers, or `?org=&team=` on
/// the URL (for MCP clients that can't set headers).
/// The scope a request names with `?scope=` (percent-encoded: `team%3Ataubank`).
fn named_scope(query: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "scope")
        .map(|(_, v)| {
            v.replace("%3A", ":")
                .replace("%3a", ":")
                .replace("%2F", "/")
                .replace("%2f", "/")
        })
        .filter(|v| !v.is_empty())
}

/// `?scope=mine`: the caller's own memory, a user scope beside their org's and teams'. Only a person signed in
/// through the deployment's own provider with a verified email, who belongs to an org here (or the one caller
/// of a server that identifies no one), has one, named from a hash of their id, so no one can name
/// another's; what is remembered there is readable by them alone.
async fn mine_scope(state: &State, who: &Principal, via: &SignIn) -> Result<Scope> {
    if !state.fixed() {
        anyhow::ensure!(
            via.person && via.key.is_none(),
            "scope=mine is a person's own memory: {} is a key and has none",
            who.user()
        );
        // The scope is named from the caller's id, so the id must be one the deployment vouches for: its own
        // provider or the platform's Auth0 tenant (whose sign-ins carry the org their Organization binds, and
        // only with an email said to be verified), not an org's (which vouches for its own members only, and
        // could name anyone), and an email the provider says is verified.
        anyhow::ensure!(
            (via.orgs.is_none() || via.auth0) && via.verified_email,
            "scope=mine needs a sign-in through this deployment's identity provider with a verified email"
        );
        // And a person the directory still holds: one removed from every org loses it too.
        let store = state.store.read().unwrap().clone();
        let dir = crate::people::directory::Directory::load(&store).await?;
        anyhow::ensure!(
            dir.memberships(who.user(), via)
                .as_object()
                .is_some_and(|m| !m.is_empty()),
            "scope=mine is for members of an org here: {} belongs to none",
            who.user()
        );
    }
    let scope = Scope::User(mine_id(who.user()));
    let store = state.store.read().unwrap().clone();
    state.serve(&store, &scope).await?;
    state.read(&scope);
    Ok(scope)
}

/// The name of a person's own scope: `u` and the first 16 hex digits of the sha256 of their id, which is a
/// valid scope name and keeps their email out of table names.
fn mine_id(user: &str) -> String {
    use sha2::Digest;
    let h = sha2::Sha256::digest(crate::auth::norm_id(user).as_bytes());
    format!("u{}", &crate::auth::hex(&h)[..16])
}

/// A scope a request named: only the dev loop's server ([`Options::any_scope`]) reads one other than its own,
/// and only one its catalog holds.
async fn any_scope(state: &State, named: &str) -> Result<Scope> {
    let scope = Scope::parse(named)?;
    if scope == state.scope {
        return Ok(scope);
    }
    anyhow::ensure!(
        state.any_scope,
        "this server serves {} only: it reads no scope a request names",
        state.scope
    );
    let store = state.store.read().unwrap().clone();
    anyhow::ensure!(
        store.scopes().await?.contains(&scope),
        "no scope {scope} in this catalog"
    );
    Ok(scope)
}

/// What a request reads within its scope: a branch (`x-memstore-branch` or `?branch=`; main otherwise), a
/// workspace snapshot to pin it to (`x-memstore-at` or `?at=`), and the date its searches are asked from
/// (`x-memstore-as-of` or `?as_of=`; `search_memory`'s own `as_of` wins over it).
#[derive(Default)]
struct View {
    branch: Option<String>,
    at: Option<String>,
    as_of: Option<String>,
    /// `x-memstore-surface` or `?surface=` is `browser`: `/mcp` also lists `list_facts` and `list_advice`, for
    /// the memory browser page. No other caller is offered them.
    browser: bool,
    /// `x-memstore-hooks` or `?hooks=` is `sessions`: the client's hooks open and close each conversation's
    /// session (the Claude Code and Cursor plugins), so its agent isn't offered start_session or end_session nor
    /// told to call them. An agent that closed its own session spent its last turn on it, and its answer was lost.
    hooked: bool,
}

impl View {
    fn of(req: &Request<Incoming>) -> View {
        let query: HashMap<&str, &str> = req
            .uri()
            .query()
            .unwrap_or_default()
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .collect();
        let pick = |header: &str, param: &str| {
            req.headers()
                .get(header)
                .and_then(|v| v.to_str().ok())
                .or_else(|| query.get(param).copied())
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        View {
            branch: pick("x-memstore-branch", "branch"),
            at: pick("x-memstore-at", "at"),
            as_of: pick("x-memstore-as-of", "as_of"),
            browser: pick("x-memstore-surface", "surface").as_deref() == Some("browser"),
            hooked: pick("x-memstore-hooks", "hooks").as_deref() == Some("sessions"),
        }
    }

    /// Main as it is now: the only view writes go to.
    fn is_main(&self) -> bool {
        self.at.is_none() && self.branch.as_deref().is_none_or(|b| b == MAIN)
    }
}

/// The org a request selects ([`selection`]), an alias (`set_names`) taken as the org it is one of: the request
/// then names that org in `x-memstore-org`, so everything after (its cell, the provider it signs in with, its
/// scope, `/admin`) sees the org's own name, and membership is checked against that org alone. A name that is
/// no alias stays as it is.
async fn named_org(state: &State, req: &mut Request<Incoming>) -> Option<String> {
    let named = selection(req).0?;
    let store = state.store.read().unwrap().clone();
    let org = store
        .directory_behind()
        .await
        .ok()
        .and_then(|f| f.dir.org_named(&named).map(str::to_string))
        .filter(|o| *o != named);
    let Some(org) = org else {
        return Some(named);
    };
    match org.parse() {
        Ok(v) => {
            req.headers_mut().insert("x-memstore-org", v);
            Some(org)
        }
        Err(_) => Some(named),
    }
}

fn selection(req: &Request<Incoming>) -> (Option<String>, Option<String>) {
    let query: HashMap<&str, &str> = req
        .uri()
        .query()
        .unwrap_or_default()
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .collect();
    let pick = |header: &str, param: &str| {
        req.headers()
            .get(header)
            .and_then(|v| v.to_str().ok())
            .or_else(|| query.get(param).copied())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    (
        pick("x-memstore-org", "org"),
        pick("x-memstore-team", "team"),
    )
}

/// OAuth protected-resource metadata (RFC 9728), as MCP clients read it: the identity provider callers
/// sign in with, plus the client id `memstore auth login` uses there. For an org with its own provider
/// (`?org=`), that one; for an org bound to an Auth0 Organization, the platform's Auth0 tenant and that
/// Organization. None when there is nowhere to sign in.
async fn protected_resource(state: &State, base: &str, org: Option<&str>) -> Option<Value> {
    let auth = state.token_auth()?;
    let meta =
        |issuer: &str, client_id: Option<String>, secret: Option<String>, org: Option<&str>| {
            json!({
                "resource": format!("{base}/mcp"),
                "authorization_servers": [issuer],
                "bearer_methods_supported": ["header"],
                "scopes_supported": ["openid", "email", "offline_access"],
                // Not in RFC 9728: identity providers such as Google don't register clients dynamically, so
                // the server names the CLI's (a public client: its secret, if the provider issues one, isn't one).
                "memstore_cli_client_id": client_id,
                "memstore_cli_client_secret": secret,
                // A sign-in through this provider counts in this org only.
                "memstore_org": org,
            })
        };
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    // The platform's Auth0 tenant, through the CLI's own Auth0 application: for an org bound to an Auth0
    // Organization, a sign-in into that Organization (the only kind that counts there).
    let auth0_meta = |a: &auth::tokens::Auth0, org: Option<(&str, &str)>| {
        let client_id =
            var("AMPUP_MEMORY_AUTH0_CLI_CLIENT_ID").or_else(|| a.client_ids().first().cloned());
        let mut m = meta(a.issuer(), client_id, None, org.map(|(o, _)| o));
        m["memstore_auth0_organization"] = json!(org.map(|(_, id)| id));
        // Where a person this tenant signed in, in no org yet, makes their own (`POST` with the sign-in's ID
        // token): a sign-up service beside this server. Unset, there is none and the field is left out.
        if let Some(url) = signup_url() {
            m["memstore_signup_url"] = json!(url);
        }
        if let Some(port) =
            var("AMPUP_MEMORY_AUTH0_CLI_CALLBACK_PORT").and_then(|p| p.parse::<u16>().ok())
        {
            m["memstore_cli_callback_port"] = json!(port);
        }
        m
    };
    if let Some(o) = org {
        let store = state.store.read().unwrap().clone();
        match crate::people::directory::Directory::load(&store).await {
            Ok(dir) => {
                if let Some(p) = dir.orgs.get(o).and_then(|x| x.provider.as_ref()) {
                    use crate::people::directory::ClientType;
                    // A confidential client's secret is never handed out, however it got into the
                    // directory (`plan` refuses it). Providers set up before the type was declared keep
                    // theirs, which `identity check` flags.
                    let served = p
                        .client_secret
                        .as_deref()
                        .filter(|_| p.client_type != Some(ClientType::Confidential));
                    // The directory holds a reference (env:AMPUP_MEMORY_IDP_SECRET_…) or the sealed secret, never the secret.
                    let secret = served.and_then(|s| {
                        auth::secret::resolve(o, s, state.secret_key.as_ref(), &|n| {
                            state.secret_var(n)
                        })
                        .map_err(|e| eprintln!("org {o}'s client secret: {e:#}"))
                        .ok()
                    });
                    return Some(meta(
                        &p.issuer,
                        p.client_ids.first().cloned(),
                        secret,
                        Some(o),
                    ));
                }
                // An org's own provider comes first: one it requires takes no Auth0 sign-in.
                if let (Some(a), Some(id)) = (
                    auth.auth0(),
                    dir.orgs.get(o).and_then(|x| x.auth0_org.as_deref()),
                ) {
                    return Some(auth0_meta(a, Some((o, id))));
                }
            }
            Err(e) => eprintln!("directory unavailable: {e:#}"),
        }
    }
    let Some(oidc) = auth.oidc() else {
        // No sign-in of the server's own: the tenant's, where Auth0 asks which Organization.
        return auth.auth0().map(|a| auth0_meta(a, None));
    };
    let client_id =
        var("AMPUP_MEMORY_OIDC_CLI_CLIENT_ID").or_else(|| oidc.audiences.first().cloned());
    let mut m = meta(
        &oidc.issuer,
        client_id,
        var("AMPUP_MEMORY_OIDC_CLI_CLIENT_SECRET"),
        None,
    );
    // For providers that only take registered redirect URIs (Auth0, Okta): the loopback port the CLI's
    // client has registered, `http://127.0.0.1:<port>/callback`. Unset, the CLI takes any free port (RFC 8252).
    if let Some(port) =
        var("AMPUP_MEMORY_OIDC_CLI_CALLBACK_PORT").and_then(|p| p.parse::<u16>().ok())
    {
        m["memstore_cli_callback_port"] = json!(port);
    }
    Some(m)
}

/// Where a person signed in through the platform's Auth0 tenant, in no org yet, makes their own org
/// (`AMPUP_MEMORY_SIGNUP_URL`): an https URL, or http on this machine. Anything else is left out.
fn signup_url() -> Option<String> {
    let v = std::env::var("AMPUP_MEMORY_SIGNUP_URL").ok()?;
    let u = reqwest::Url::parse(v.trim()).ok()?;
    let local = matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    (u.scheme() == "https" || (u.scheme() == "http" && local)).then(|| u.to_string())
}

/// How a person signed in, for the audit log.
fn provider_of(via: &SignIn) -> audit::Provider {
    match via.orgs {
        _ if via.auth0 => audit::Provider::Auth0,
        Some(_) => audit::Provider::Org,
        None => audit::Provider::Server,
    }
}

/// The org a refusal, a sign-in or a key's use is recorded under, and which incarnation of it (its
/// [`Org::created_at`]), both from one directory fold: a key's own org while that fold holds the key;
/// else `org`, if the caller is authenticated as belonging to it there (a member, or signed in through
/// its provider). Anyone else's goes under no org, so nobody writes into an org's audit from outside
/// it, and nothing of an org deleted under a name lands in the audit of the org created under it again.
///
/// [`Org::created_at`]: crate::people::directory::Org::created_at
async fn member_org(
    state: &State,
    who: Option<&Principal>,
    via: &SignIn,
    org: Option<&str>,
) -> Option<(String, i64)> {
    let store = state.store.read().unwrap().clone();
    let f = store.directory().await.ok()?;
    member_org_in(&f, who, via, org)
}

/// [`member_org`] in the directory fold `f`.
fn member_org_in(
    f: &crate::people::directory::Folded,
    who: Option<&Principal>,
    via: &SignIn,
    org: Option<&str>,
) -> Option<(String, i64)> {
    if let Some(k) = &via.key {
        let o = f.dir.orgs.get(&k.org)?;
        return o
            .keys
            .values()
            .any(|sk| sk.sha256 == k.sha256)
            .then(|| (k.org.clone(), o.created_at));
    }
    let (who, org) = (who?, org?);
    let o = f.dir.orgs.get(org)?;
    f.dir
        .access(who.user(), via)
        .contains_key(org)
        .then(|| (org.to_string(), o.created_at))
}

/// Whether this sign-in is an operator's own (through the operators' Organization, not a key made from it): it reads
/// all of any org's memory it selects ([`Principal::reading_all`]), and its sign-ins and reads are audited in the
/// operator's view rather than the org's.
fn operator_reads(via: &SignIn) -> bool {
    via.operator && via.key.is_none()
}

/// Whether this sign-in is a super admin's own (`AMPUP_MEMORY_SUPER_ADMINS`, never a key): like an operator's, it reads
/// all of any org's memory it selects ([`Principal::reading_all`]); unlike one, its sign-ins and reads stay in the
/// org's audit, and where it is a member it stays one.
fn super_admin_reads(via: &SignIn) -> bool {
    via.super_admin && via.person && via.key.is_none()
}

/// The routes on which the operator's admin key reads an org it selects ([`operator_key_reads`]): those that only read
/// its memory (search, queries, episodes, the Explorer's browse and its lists, lessons). Never one that writes
/// (`/remember`, `/ingest`, `/facts`, `/sessions`, `/mcp`, whose tools write too).
const OPERATOR_KEY_READS: [&str; 7] = [
    "/search",
    "/query",
    "/episode",
    "/browse",
    "/facts/list",
    "/advice/list",
    "/lessons",
];

/// Whether this request is the operator's admin key (a keys-file key marked admin, no org's key, platform's or
/// provisioner's) reading an org it selected (`org`) on one of [`OPERATOR_KEY_READS`]: it reads there as the org's
/// admins do (what the org shares with everyone, and their views, as lessons), the org's scope only (not a team's, as
/// an operator is in none), and its reads are audited in the operator's view ([`operator_reads`]). Not what people keep
/// to themselves (a person's notes or profile): only the operator's own sign-in reads those. It already exports,
/// ingests into and retracts in any org; this lets it read what the org's members read without being one.
fn operator_key_reads(
    via: &SignIn,
    superuser: bool,
    path: &str,
    org: Option<&str>,
    query: &str,
) -> bool {
    superuser
        && !via.person
        && !via.operator
        && via.key.is_none()
        && via.platform.is_none()
        && via.provisioner.is_none()
        && via.local_admin.is_none()
        && org.is_some()
        && named_scope(query).is_none()
        && OPERATOR_KEY_READS.contains(&path)
}

/// A person's sign-in into `org`, for the audit, if they belong to it: recorded beside the request rather than on its
/// way, since whether they belong is the directory's, which a request in a burst may otherwise wait on another's
/// reading of. Nothing the request answers depends on it.
fn record_signin(state: &Arc<State>, who: &Principal, via: &SignIn, org: Option<&str>) {
    if !via.person {
        return;
    }
    // An operator's sign-in is the platform's to know of, not the org's: the operator's view (no org).
    if operator_reads(via) {
        state.audit.signin(None, who.user(), provider_of(via));
        return;
    }
    let (state, who, via, org) = (
        state.clone(),
        who.clone(),
        via.clone(),
        org.map(String::from),
    );
    tokio::spawn(async move {
        if let Some((o, i)) = member_org(&state, Some(&who), &via, org.as_deref()).await {
            state
                .audit
                .signin(Some((&o, i)), who.user(), provider_of(&via));
        }
    });
}

/// The routes a personal key reaches: its member's reads, notes, sessions and advice, as an app or a script
/// that isn't an MCP client calls them, and `/mcp` itself.
const PERSONAL_KEY_ROUTES: &[&str] = &[
    "/me",
    "/doctor",
    "/search",
    "/query",
    "/episode",
    "/document",
    "/browse",
    "/facts/list",
    "/advice/list",
    "/lessons",
    "/advice/seed",
    "/brief",
    "/remember",
    "/learn",
    "/learn/status",
    "/forget",
    "/sessions",
    "/sessions/end",
    "/advice",
    "/runs",
    "/runs/reward",
    "/feedback",
    "/pin",
    "/mcp",
];

/// `/skills/review`: the skills (a connected repository's and the compiled ones) with how the sessions that used them
/// went (`list`), one with its newest proposal (`get`), and a review that proposes its next revision (`review`, an
/// admin's).
/// What a `/skills/review` caller may do there.
#[derive(Clone, Copy)]
struct SkillCaller {
    /// Ask for a review, and approve one for a pull request: the memory's admins.
    may_review: bool,
    /// Signed in with a key (an ingest feed, a file key), not as a person: imports no skill.
    keyed: bool,
    /// Reviews read what happened in sessions: where the scope learns advice from them.
    learns: bool,
    /// The org's own ingest key: its connector, which lists what to open pull requests for and says what came of
    /// them.
    connector: bool,
    /// Reads who ran each session that used a skill, and its task, not only their own ([`every_session`]).
    sees_all: bool,
}

async fn skill_review_op(
    store: &Store,
    session: &Session,
    scope: &Scope,
    who: &Principal,
    args: &Value,
    caller: SkillCaller,
) -> Result<Value> {
    use crate::skill_review as rs;
    let SkillCaller {
        may_review,
        keyed,
        learns,
        connector,
        sees_all,
    } = caller;
    let refused = |e: anyhow::Error| -> anyhow::Error {
        match e.downcast_ref::<rs::Refused>() {
            Some(r) => ToolError(r.0.clone()).into(),
            None => e,
        }
    };
    let op = args["op"].as_str().unwrap_or("list");
    // The connector's ops, and only the connector's: what it lists is the engine's to read, not a reader's.
    if connector || matches!(op, "connector_list" | "pr") {
        if !connector {
            return Err(
                ToolError(format!("{op} is the org's connector's (its ingest key)")).into(),
            );
        }
        return match op {
            "connector_list" => Ok(json!({"proposals": rs::for_connector(store, scope).await?})),
            "pr" => {
                let key = args["skill"].as_str().unwrap_or_default();
                let Some(skill) = rs::by_key(store, scope, key).await.map_err(refused)? else {
                    return Err(ToolError(format!("no repository skill {key:?}")).into());
                };
                let pr = rs::pr_reported(store, scope, &skill, &args["pr"])
                    .await
                    .map_err(refused)?;
                // The Skills lists (kept answers) show the pull request at once.
                crate::kept_answers::changed(&scope.namespace(), "a skill's pull request reported");
                Ok(json!({ "pr": pr }))
            }
            _ => Err(ToolError(format!(
                "the connector's ops are connector_list and pr, not {op:?}"
            ))
            .into()),
        };
    }
    let bad = |m: &str| -> anyhow::Error { ToolError(m.to_string()).into() };
    let one = || async {
        let wanted = args["skill"].as_str().unwrap_or_default().trim();
        if wanted.is_empty() {
            return Err(bad(
                "skill names one: its key (repo-skills/... or skills/...) or its name",
            ));
        }
        match rs::find(session, store, who, wanted).await {
            Ok(Some(s)) => Ok(s),
            Ok(None) => Err(bad(&format!("no skill {wanted:?} you can read here"))),
            Err(e) => match e.downcast_ref::<rs::Ambiguous>() {
                Some(a) => Err(bad(&a.to_string())),
                None => Err(e),
            },
        }
    };
    // The scope's sessions, for a skill's own page and its review: a list is kept (`rs::list`), and reads them
    // only when it is worked out.
    let sessions = || async {
        let t = std::time::Instant::now();
        let all = rs::sessions(store, scope).await?;
        crate::phases::mark("skills sessions");
        if t.elapsed() > std::time::Duration::from_secs(2) {
            eprintln!(
                "skills: reading {}'s {} sessions took {} ms",
                scope,
                all.len(),
                t.elapsed().as_millis()
            );
        }
        anyhow::Ok(all)
    };
    match op {
        "list" => {
            let origin = args["origin"].as_str().and_then(rs::Origin::parse);
            // Only those with a proposal (`proposed`): the Studio's count of revisions proposed, and their list.
            let proposed_only = args["proposed"].as_bool().unwrap_or(false);
            // Whether it is the list as memory stands now: a kept list is answered while the next is worked out
            // when a session, vote or skill came since (`rs::list`), and the page reads it again shortly
            // (`refreshing`), so a session that just ended shows on it.
            // A page (`limit`) filters by `origin` itself, so it can count every origin for the Studio's type filter.
            let paging = args["limit"].is_u64();
            let listed = if paging { None } else { origin };
            let (out, now) =
                crate::kept_answers::sharable(rs::list(store, session, who, listed, proposed_only))
                    .await;
            let out = out?;
            // A page of it (`limit`, from `offset`), where the caller asks for one: those that `q` names (in their
            // name, title, description or repository) and, with `attention`, those whose newest review proposes a
            // change nobody has acted on, grouped as the page shows them. Without `limit`, all of them as before.
            let Some(limit) = args["limit"].as_u64() else {
                return Ok(json!({"skills": *out, "may_review": may_review, "refreshing": !now}));
            };
            let mut page = rs::page(
                &out,
                rs::PageFilter {
                    q: args["q"].as_str().unwrap_or_default(),
                    attention: args["attention"].as_bool().unwrap_or(false),
                    origin,
                    source: args["source"].as_str(),
                },
                args["offset"].as_u64().unwrap_or(0) as usize,
                limit.min(200) as usize,
                may_review,
            );
            page["refreshing"] = json!(!now);
            Ok(page)
        }
        "get" => {
            let s = one().await?;
            let all = sessions().await?;
            let (g, used) = rs::grade(store, scope, who, &s, &all).await?;
            let p = rs::proposal(session, store, &s).await?;
            let mut v = rs::summary(&s, &g, &p);
            v["body"] = json!(s.body);
            v["uses"] = rs::uses_of(&used, who, sees_all);
            v["versions"] = json!(rs::versions(session, store, who, &s).await?);
            v["proposal"] = p.unwrap_or(Value::Null);
            v["may_review"] = json!(may_review);
            // A repository's skill the team imported a copy of too, both of which this reader reads: the copy, whether
            // it is the same file, and how often it was used outside the repository (where the copy, not the
            // repository's, is the one on disk): what retiring it would take away.
            if s.origin == rs::Origin::Repo
                && let Ok(Some(t)) = rs::twins(session, store, who, &s.key).await
            {
                let (outside, _) = rs::grade(store, scope, who, &t.imported, &all).await?;
                v["imported_copy"] = json!({
                    "key": t.imported.key, "same": t.same, "at": t.imported.at,
                    "uses_outside": outside.uses, "people_outside": outside.people,
                });
            }
            Ok(v)
        }
        // An imported copy of a repository's skill, taken care of by an admin: retired (the repository's stays, with
        // the copy's votes), or its text proposed into the repository as a revision (opened as a pull request once
        // approved).
        op @ ("retire_copy" | "merge_copy") => {
            if !may_review {
                return Err(bad(
                    "an imported copy is retired or merged by the memory's admins",
                ));
            }
            let wanted = args["skill"].as_str().unwrap_or_default().trim();
            let found = match rs::twins(session, store, who, wanted).await {
                Ok(found) => found,
                // A name more than one skill goes by is named by its key, as `get` says.
                Err(e) => match e.downcast_ref::<rs::Ambiguous>() {
                    Some(a) => return Err(bad(&a.to_string())),
                    None => return Err(refused(e)),
                },
            };
            let Some(t) = found else {
                return Err(bad(&format!(
                    "{wanted:?} names no repository skill with an imported copy you read here"
                )));
            };
            match op {
                "retire_copy" => rs::retire_copy(store, scope, who.user(), &t).await,
                _ => {
                    let p = rs::merge_copy(store, scope, who, &t)
                        .await
                        .map_err(refused)?;
                    Ok(json!({"proposal": p}))
                }
            }
        }
        // The imported skills the caller may read, each as an agent loads it: what the client writes where Claude Code
        // loads skills from, at a session's start.
        "imported" => {
            let skills = rs::imported(session, store, who).await?;
            Ok(json!({"skills": skills.iter().map(|s| json!({
                "name": s.name, "key": s.key, "episode_id": s.episode_id, "at": s.at,
                "skill_md": rs::as_loaded(s),
            })).collect::<Vec<_>>()}))
        }
        // A person who reads the memory adds skills: each `{path, body}` a SKILL.md (Studio's upload,
        // `ampup-memory-client skills push`), read by whom `share` says: `me` (the default), `group:<g>` or `org`.
        // A key (an ingest feed) imports none, and a member updates only the skills they imported; an admin updates
        // any the org reads.
        "import" => {
            if keyed && !may_review {
                return Err(bad("skills are imported by the memory's people, not a key"));
            }
            let files: Vec<(String, String)> = args["skills"]
                .as_array()
                .ok_or_else(|| bad("import takes skills: [{path, body}]"))?
                .iter()
                .map(|f| {
                    Some((
                        f["path"].as_str()?.trim().to_string(),
                        f["body"].as_str()?.to_string(),
                    ))
                })
                .collect::<Option<_>>()
                .ok_or_else(|| bad("each skill is {path, body}, both strings"))?;
            // A skill the memory has already as another kind is refused, unless the importer asks for a copy anyway.
            let on_duplicate = match args["duplicates"].as_str() {
                Some("import") => rs::OnDuplicate::Import,
                None | Some("skip") => rs::OnDuplicate::Skip,
                Some(other) => {
                    return Err(bad(&format!("duplicates is skip or import, not {other:?}")));
                }
            };
            // Who reads them: the importer alone unless the import says otherwise.
            let share = rs::Share::parse(args["share"].as_str()).map_err(|e| bad(&e))?;
            rs::import(store, scope, who, may_review, &files, on_duplicate, &share)
                .await
                .map_err(refused)
        }
        "review" => {
            if !may_review {
                return Err(bad("a review is asked for by the memory's admins"));
            }
            let s = one().await?;
            let Some(cx) = crate::extract::Extractor::advice_from_env()? else {
                return Err(bad("no learning model is set here (AMPUP_MEMORY_ADVICE)"));
            };
            let all = sessions().await?;
            let mut p = rs::review(store, scope, who, &cx, &s, &all, learns).await?;
            // The scope's kept answers (its Skills lists among them) are worked out again on their next read, so
            // the proposal shows there at once.
            crate::kept_answers::changed(&scope.namespace(), "a skill's revision proposed");
            // What it rests on is the engine's to check, as `get` serves it.
            p.as_object_mut().map(|o| o.remove("rests_on"));
            Ok(json!({"proposal": p}))
        }
        "approve" => {
            if !may_review {
                return Err(bad("a pull request is approved by the memory's admins"));
            }
            let s = one().await?;
            let p = rs::approve(store, scope, who, &s).await.map_err(refused)?;
            // The Skills lists (kept answers) show it approved at once.
            crate::kept_answers::changed(&scope.namespace(), "a skill's pull request approved");
            Ok(json!({"proposal": p}))
        }
        op => Err(bad(&format!(
            "op is list, get, review, approve, import, imported, retire_copy or merge_copy, not {op:?}"
        ))),
    }
}

/// A service key's org (and incarnation, see [`member_org`]) and audit id: a directory key (imported
/// file keys included) is `key:<org>/<name>` in its org. A keys-file key reads no org's memory.
/// Whether a browse reads every person's sessions on the advice page, not only the caller's own: an org's admins
/// (and the operator) on the org's own memory, never a service key or in a team's (isolated from its org's admins),
/// and only where the org shows its people's activity, as Studio's activity does. Notes are read by their ACL alone.
async fn every_session(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
) -> bool {
    via.key.is_none()
        && matches!(scope, Scope::Org | Scope::NamedOrg(_))
        && match scope.org_name() {
            Some(org) => Box::pin(crate::people::directory::Directory::behind(store))
                .await
                .is_ok_and(|d| {
                    d.shows_activity(org) && (superuser || d.is_admin(who.user(), via, org))
                }),
            None => false,
        }
}

async fn key_caller(state: &State, via: &SignIn) -> Option<((String, i64), String)> {
    let k = via.key.as_ref()?;
    Some((member_org(state, None, via, None).await?, k.user()))
}

/// Whether this is a person signed in as themselves (an identity-provider token: an MCP client's sign-in, the CLI's,
/// the console's), whose use the audit counts as theirs (`audit::Kind::Use`). Not a key of any kind, a recorder or
/// platform key acting for a member (that key's `key` row names them), nor an operator (the operator's view).
fn own_sign_in(via: &SignIn) -> bool {
    via.person
        && via.key.is_none()
        && !via.recorded
        && via.platform.is_none()
        && !operator_reads(via)
}

/// A request's use of `scope` through `route` (a read, or a `write`), for the audit, once it is let through: a service
/// key's, per key ([`audit::Recorder::key_use`]), or a person's own sign-in's, per person, in an org they belong to
/// ([`audit::Recorder::person_use`]; none in their personal memory). A person's org is read from the directory the
/// request was signed in by ([`Store::directory_behind`]), as a read's is, so the request never waits on it.
async fn record_use(
    state: &State,
    who: Option<&Principal>,
    via: &SignIn,
    scope: &Scope,
    route: &'static str,
    write: bool,
) {
    if let Some(((org, i), key)) = key_caller(state, via).await {
        // A personal key's use names its owner, the member it was made for.
        let owner = via.key.as_ref().and_then(|k| k.owner.as_deref());
        state
            .audit
            .key_use((&org, i), &key, owner, &scope.to_string(), route, write);
        count_key_use(state, via, &org).await;
        return;
    }
    let Some(who) = who.filter(|_| own_sign_in(via)) else {
        return;
    };
    let store = state.store.read().unwrap().clone();
    let Ok(f) = store.directory_behind().await else {
        return;
    };
    if let Some((org, i)) = member_org_in(&f, Some(who), via, scope.org_name()) {
        state
            .audit
            .person_use((&org, i), who.user(), &scope.to_string(), route, write);
    }
}

/// The MCP tools whose calls leave no `read` row: those that only write memory (a note, its removal or end), and those
/// whose answer serves none of it as a read does (a skill's text, an answer's log, advice, whose serving is counted
/// apart).
const NO_READ_ROW: [&str; 6] = [
    "/mcp remember_memory",
    "/mcp forget_memory",
    "/mcp close_memory",
    "/mcp skills",
    "/mcp log_answer",
    "/mcp get_advice",
];

/// The MCP tool call a request makes: the path it is recorded under (a tool the server doesn't offer is
/// `/mcp other`, so the audit never holds a caller's text), and whether it writes.
fn tool_call(body: &[u8]) -> Option<(&'static str, bool)> {
    let c: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    // Only a call with an id is answered (see `mcp`): a notification runs nothing.
    if c["method"] != "tools/call" || c.get("id").is_none() {
        return None;
    }
    let path = audit::mcp_path(c["params"]["name"].as_str().unwrap_or_default());
    Some((path, audit::MCP_WRITES.contains(&path)))
}

/// The MCP tool call a recorder key or a platform makes in a member's or a tenant's name, as its `key` row records
/// it ([`tool_call`]): none for a message that runs no tool (a caller's own use records none either), nor, `acting`
/// for a member, for a tool `mcp` refuses a key acting for one ([`ACTING_TOOLS`]).
fn acting_tool_call(body: &[u8], acting: bool) -> Option<(&'static str, bool)> {
    let (path, write) = tool_call(body)?;
    let tool = path.strip_prefix("/mcp ").unwrap_or(path);
    (!acting || ACTING_TOOLS.contains(&tool)).then_some((path, write))
}

/// The MCP lobby for a person who named no org and whom the directory holds in several orgs or none
/// ([`lobby`]); `None` for anyone else, whose refusal stands.
async fn mcp_lobby(
    state: &State,
    who: &Principal,
    via: &SignIn,
    org: Option<&str>,
    team: Option<&str>,
) -> Option<lobby::Lobby> {
    if org.is_some() || team.is_some() || !via.person || via.key.is_some() || state.fixed() {
        return None;
    }
    let store = state.store.read().unwrap().clone();
    let dir = crate::people::directory::Directory::load(&store)
        .await
        .ok()?;
    let user = crate::people::directory::user_id(who.user());
    lobby::Lobby::of(dir.access(&user, via).into_keys().collect())
}

/// Whether a caller's memory is the directory's to decide (else they read the served scope).
fn through_directory(state: &State, via: &SignIn, org: Option<&str>, team: Option<&str>) -> bool {
    org.is_some() || team.is_some() || state.directory_only || via.person || via.key.is_some()
}

/// The memory a caller gets: the org or team they selected, checked against the directory. With no
/// selection, the served scope, unless every caller must select one. A person signed in through the
/// identity provider always goes through the directory: the provider vouches for who they are, not for
/// what they may read. So does an org's service key: it reads its own scope, never the served one.
async fn select_scope(
    state: &State,
    who: &Principal,
    via: &SignIn,
    org: Option<&str>,
    team: Option<&str>,
) -> Result<Scope> {
    if !through_directory(state, via, org, team) {
        return Ok(state.scope.clone());
    }
    let store = state.store.read().unwrap().clone();
    if state.fixed() && state.workspaces {
        return served_workspace(state, &store, org, team).await;
    }
    anyhow::ensure!(
        !state.fixed(),
        "this server doesn't identify callers, so it serves {} only",
        state.scope
    );
    // Given by the directory as this server holds it, and, when that refuses and is more than the max staleness
    // old, by the directory read now: a membership or an org made through another server just now is taken here
    // as soon as before.
    let lagging = store
        .directory_age()
        .is_none_or(|a| a >= store.max_staleness());
    let mut dir = crate::people::directory::Directory::behind(&store).await?;
    // A team the caller's org reads (its `reads` setting) opens to them too, read only (`reads_only`, below in
    // `handle`): what they find of it through the org is theirs to open where it lives.
    let scope = match dir.resolve_reading(who.user(), via, org, team) {
        Ok(s) => s,
        Err(_) if lagging => {
            dir = crate::people::directory::Directory::load(&store).await?;
            dir.resolve_reading(who.user(), via, org, team)?
        }
        Err(e) => return Err(e),
    };
    if let Some(ws) = scope
        .org_name()
        .and_then(|o| crate::workspace::spec_of(&dir, o))
    {
        anyhow::ensure!(
            !ws.expired(crate::now_micros()),
            "workspace {} is past its time to live",
            scope.org_name().unwrap_or_default()
        );
    }
    // Another cell's scope is never opened here: `handle` sends its request to that cell (`cell::forward_read`).
    if cell::mine(&scope) {
        state.serve(&store, &scope).await?;
    }
    state.read(&scope);
    Ok(scope)
}

/// The header a recorder key names the member it acts for with (README, "Recorder keys").
const AS_HEADER: &str = "x-memstore-as";

/// Which of a server's ports a connection came in on ([`listen`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Port {
    Public,
    /// `AMPUP_MEMORY_FN_PORT`: the app's own service functions, which name a caller per row.
    Internal,
    /// [`Options::keyed_port`]: the served org's reader and writer keys only.
    Keyed,
}

/// A request the keyed port let in ([`keyed_gate`]), with its key's role. Only the server sets it: a request
/// extension, never anything a request says.
#[derive(Clone)]
struct KeyedCaller {
    role: crate::people::directory::KeyRole,
    /// A held key's name, the app it was made for ([`SignIn::held`]): its writes wait in the held queue.
    held: Option<String>,
}

/// What the keyed port answers: memory read and written through MCP and the routes the SDKs call. Everything
/// else (the Studio, `/admin`, `/metrics`, the probes, sign-in discovery, join and unsubscribe links) is not there.
const KEYED_ROUTES: &[&str] = &[
    "/mcp",
    "/search",
    "/query",
    "/episode",
    "/brief",
    "/advice",
    "/me",
    "/remember",
    "/forget",
    "/sessions",
    "/sessions/end",
    "/runs/reward",
];

/// Opens the keyed port ([`Options::keyed_port`]) beside the public one, on the same state: refused at start but on a
/// local server (`serve --local`) that serves an org the directory holds, whose keys it takes.
async fn keyed_listener(state: &Arc<State>, port: u16) -> Result<()> {
    anyhow::ensure!(
        state.fixed() && state.loopback_only,
        "a keyed port is a local server's (serve --local): a server that signs callers in takes keys on its own port"
    );
    let org = match &state.scope {
        Scope::Org | Scope::NamedOrg(_) => state.scope.org_name().unwrap_or_default(),
        other => anyhow::bail!("a keyed port serves an org's memory, not {other}"),
    };
    let store = state.store.read().unwrap().clone();
    anyhow::ensure!(
        crate::people::directory::Directory::load(&store)
            .await?
            .orgs
            .contains_key(org),
        "a keyed port takes the served org's keys, and the directory holds no org {org}: serve the default org (org)"
    );
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("keyed port 127.0.0.1:{port}"))?;
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(e) = listen(state, "127.0.0.1", port, Port::Keyed, Some(listener)).await {
            eprintln!("keyed port {port} stopped: {e:#}");
        }
    });
    Ok(())
}

/// The keyed port's check, before anything else of a request is read: a memory route ([`KEYED_ROUTES`]), on the
/// served memory as it is (no org, team or scope selected, no one acted for), with a bearer that is one of the served
/// org's own reader or writer keys, unexpired. `None` lets it through, marked with its key's role ([`KeyedCaller`]);
/// anything else is the refusal. A request without a key is refused here, never taken as the local caller.
/// `X-Forwarded-For` is neither trusted nor read: the key is the credential.
fn keyed_gate<'a>(state: &'a State, req: &'a mut Request<Incoming>) -> Boxed<'a, Option<Reply>> {
    Box::pin(async move {
        use crate::people::directory::KeyRole;
        let path = req.uri().path().to_string();
        let route = audit::route(&path);
        let refuse = |status: StatusCode, why: audit::Reason| {
            state
                .metrics
                .refusals
                .with_label_values(&[why.code()])
                .inc();
            state
                .audit
                .refusal_via(None, "-", None, route, status.as_u16(), why);
        };
        if !KEYED_ROUTES.contains(&path.as_str()) {
            return Some(json_reply(
                StatusCode::NOT_FOUND,
                json!({"error": "not on this port: it answers memory routes (/mcp, /search, /query, /episode, /remember, ...) to the org's reader and writer keys"}),
            ));
        }
        let (org, team) = selection(req);
        let query = req.uri().query().unwrap_or_default().to_string();
        let served = state.scope.org_name().unwrap_or_default();
        if org.as_deref().is_some_and(|o| o != served)
            || team.is_some()
            || named_scope(&query).is_some()
        {
            return Some(json_reply(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("this port serves {} only: send no other org, and no team or scope (x-memstore-org, x-memstore-team, ?org=, ?team=, ?scope=)", state.scope)}),
            ));
        }
        // A client set up with the served org names it (`x-memstore-org`, `?org=`): taken as naming none, since a
        // server that identifies no one refuses any selection.
        if org.is_some() {
            req.headers_mut().remove("x-memstore-org");
            let kept: Vec<&str> = query
                .split('&')
                .filter(|kv| !kv.is_empty() && kv.split_once('=').map_or(*kv, |(k, _)| k) != "org")
                .collect();
            let path_and_query = match kept.is_empty() {
                true => path.clone(),
                false => format!("{path}?{}", kept.join("&")),
            };
            let mut parts = req.uri().clone().into_parts();
            parts.path_and_query = path_and_query.parse().ok();
            match hyper::Uri::from_parts(parts) {
                Ok(uri) => *req.uri_mut() = uri,
                Err(_) => {
                    return Some(json_reply(
                        StatusCode::BAD_REQUEST,
                        json!({"error": "unreadable request target"}),
                    ));
                }
            }
        }
        if req.headers().contains_key(AS_HEADER) {
            refuse(StatusCode::FORBIDDEN, audit::Reason::AsDenied);
            return Some(json_reply(
                StatusCode::FORBIDDEN,
                json!({"error": "x-memstore-as isn't taken on this port: a key here acts for no one"}),
            ));
        }
        let bearer = req
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()?.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, t)| t.trim().to_string());
        let unauthorized = || {
            Some(json_reply(
                StatusCode::UNAUTHORIZED,
                json!({"error": "unauthorized: this port takes the org's reader and writer keys (Authorization: Bearer msk_...)"}),
            ))
        };
        let Some(token) = bearer else {
            refuse(StatusCode::UNAUTHORIZED, audit::Reason::NoCredential);
            return unauthorized();
        };
        let org = state.scope.org_name().unwrap_or_default();
        match keyed_key(state, &token, org).await {
            Ok(k) if matches!(k.role, KeyRole::Reader | KeyRole::Writer) => {
                state.key_used(&k);
                // A held key is a reader's (`plan` refuses any other), and holds only where there is a queue.
                let held = (k.held && k.role == KeyRole::Reader).then(|| k.name.clone());
                if held.is_some() && state.held.is_none() {
                    return Some(json_reply(
                        StatusCode::FORBIDDEN,
                        json!({"error": format!("{} is a held key, and this server keeps no held queue", k.user())}),
                    ));
                }
                req.extensions_mut()
                    .insert(KeyedCaller { role: k.role, held });
                None
            }
            Ok(k) => {
                refuse(StatusCode::FORBIDDEN, audit::Reason::NotMember);
                Some(json_reply(
                    StatusCode::FORBIDDEN,
                    json!({"error": format!("{} is a {} key: this port takes reader and writer keys only", k.user(), k.role.as_str())}),
                ))
            }
            Err(e) if upstream_failure(&e) => {
                eprintln!("keyed port: keys unavailable for {path}: {e:#}");
                let mut r = json_reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": "keys can't be checked for a moment, try again"}),
                );
                r.headers_mut()
                    .insert(hyper::header::RETRY_AFTER, "5".parse().unwrap());
                Some(r)
            }
            Err(e) => {
                eprintln!("keyed port: refused {path}: {e:#}");
                refuse(
                    StatusCode::UNAUTHORIZED,
                    audit::Reason::of_401(&e.to_string()),
                );
                unauthorized()
            }
        }
    })
}

/// The key `token` is among `org`'s own keys (the org's whole memory: no team's, no person's), unexpired: from the
/// directory as this server holds it, and, when that refuses and is more than the max staleness old, as read now.
async fn keyed_key(state: &State, token: &str, org: &str) -> Result<auth::OrgKey> {
    anyhow::ensure!(token.starts_with(auth::KEY_PREFIX), "not an api key");
    let mut strict = false;
    loop {
        let store = state.store.read().unwrap().clone();
        let lagging = !strict
            && store
                .directory_age()
                .is_none_or(|a| a >= store.max_staleness());
        let keys: Vec<auth::OrgKey> = directory_auth(state, strict)
            .await?
            .keys
            .into_iter()
            .filter(|k| k.org == org && k.team.is_none() && k.owner.is_none())
            .collect();
        match auth::org_key_caller(token, &keys) {
            Ok(c) => return c.key.context("a key's caller without its key"),
            Err(_) if lagging => strict = true,
            Err(e) => return Err(e),
        }
    }
}

/// An answer of [`handle`]'s.
type Reply = Response<Full<Bytes>>;

/// A future of a request's, boxed where it is made: [`handle`] holds a pointer to it, never the future itself.
/// A debug build polls `handle` in a frame of over 4 MB on worker stacks of 8 (`src/main.rs`), so what only some
/// requests do is kept out of it, its future and its temporaries both.
type Boxed<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

fn json_reply(code: StatusCode, body: Value) -> Reply {
    Response::builder()
        .status(code)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

/// A 403 to the audit log, as [`handle`] keeps every refusal: of `org` only when the caller belongs to it.
fn audit_refusal(
    state: &State,
    route: &'static str,
    org: Option<(String, i64)>,
    (actor, via): (&str, &SignIn),
    why: audit::Reason,
) {
    state
        .metrics
        .refusals
        .with_label_values(&[why.code()])
        .inc();
    let org = org.as_ref().map(|(o, i)| (o.as_str(), *i));
    let by = refusal_voucher(via);
    state
        .audit
        .refusal_via(org, actor, by.as_deref(), route, 403, why)
}

/// The 403 for a request on `path` whose caller `who` (`via`) may not do what `x-memstore-as` (`acting_as`)
/// asks, if it may not: the header from anyone but a recorder key (on a server that identifies no one, its one
/// caller), the operator's admin key included, or a recorder key without it anywhere but `/me` (`me`), since it
/// does nothing as itself. Never ignored.
fn recorder_refusal<'a>(
    state: &'a State,
    route: &'static str,
    (who, via): (Option<&'a Principal>, &'a SignIn),
    acting_as: Option<&'a str>,
    (superuser, me): (bool, bool),
    sel_org: Option<&'a str>,
    path: &'a str,
) -> Boxed<'a, Option<Reply>> {
    Box::pin(async move {
        if acting_as.is_some() && !state.fixed() && (superuser || via.recorder_key().is_none()) {
            let w = who.map_or("-", |w| w.user());
            let why = format!(
                "{w} may not act for anyone: x-memstore-as is a recorder key's (ampup-memory apikey create --role recorder)"
            );
            eprintln!("refused {path} for {w}: {why}");
            let mine = member_org(state, who, via, sel_org).await;
            audit_refusal(state, route, mine, (w, via), audit::Reason::AsDenied);
            return Some(json_reply(StatusCode::FORBIDDEN, json!({"error": why})));
        }
        if let (Some(w), Some(k), None) = (who, via.recorder_key(), acting_as)
            && !me
        {
            let why = format!(
                "{} is a recorder key: it records runs, rewards them and asks advice for a member of {} it names in x-memstore-as, and does nothing as itself",
                k.user(),
                k.team
                    .as_ref()
                    .map_or(k.org.clone(), |t| format!("{}/{t}", k.org))
            );
            eprintln!("refused {path} for {}: {why}", w.user());
            let mine = member_org(state, Some(w), via, None).await;
            audit_refusal(
                state,
                route,
                mine,
                (w.user(), via),
                audit::Reason::RecorderAlone,
            );
            return Some(json_reply(StatusCode::FORBIDDEN, json!({"error": why})));
        }
        None
    })
}

/// The member a request names in `x-memstore-as` ([`act_as`]), and how they count as signed in, with the
/// recorder key's use audited for them (`used`: the route or MCP tool it is recorded under, and whether it writes;
/// none, nothing is); or the answer refusing it (403, a 400 for a name that is no email, 500 with the directory
/// unavailable), the refusal audited under `route`.
fn acting_for<'a>(
    state: &'a State,
    (route, path, used): (&'static str, &'a str, Option<(&'static str, bool)>),
    (w, via): (&'a Principal, &'a SignIn),
    scope: &'a Scope,
    named_scope: bool,
    named: &'a str,
) -> Boxed<'a, std::result::Result<(Principal, SignIn), Reply>> {
    Box::pin(async move {
        match act_as(state, w, via, scope, named_scope, named).await {
            Ok((person, as_via)) => {
                if let Some(k) = via.recorder_key()
                    && let Some((used, write)) = used
                    && let Some((org, i)) = member_org(state, None, via, None).await
                {
                    state.audit.key_use_as(
                        (&org, i),
                        &k.user(),
                        &scope.to_string(),
                        used,
                        write,
                        person.user(),
                    );
                    count_key_use(state, via, &org).await;
                }
                Ok((person, as_via))
            }
            Err(e) => {
                let (status, why) = match (
                    e.downcast_ref::<BadRequest>(),
                    e.downcast_ref::<Forbidden>(),
                ) {
                    (Some(b), _) => (StatusCode::BAD_REQUEST, b.0.clone()),
                    (_, Some(f)) => (StatusCode::FORBIDDEN, f.0.clone()),
                    (None, None) => {
                        eprintln!("x-memstore-as for {} failed: {e:#}", w.user());
                        crate::report::failure("x-memstore-as", &e);
                        return Err(json_reply(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({"error": "the directory is unavailable"}),
                        ));
                    }
                };
                eprintln!("refused {path} for {}: {why}", w.user());
                if status == StatusCode::FORBIDDEN {
                    let mine = member_org(state, Some(w), via, None).await;
                    audit_refusal(
                        state,
                        route,
                        mine,
                        (w.user(), via),
                        audit::Reason::AsNotMember,
                    );
                }
                Err(json_reply(status, json!({"error": why})))
            }
        }
    })
}

/// The member a request acts for (`x-memstore-as`, which named `named`), and how they count as signed in, in place
/// of the caller `who` (`via`) the request authenticated as, in `scope` (`named_scope`: a request's `?scope=`
/// chose it):
/// - on a server that identifies no one, the name as given (operator trust: that server identifies nobody
///   else either), reading as its one caller reads: its runs' traces and sessions are kept to that name, and
///   their rewards, its day's caps, the judge and the evidence gate are that name's;
/// - else a recorder key's member: one the directory holds in the key's own org, and in its team for a team's
///   key (never one only an email domain or a provider group admits: the key proves nothing about anyone), not
///   disabled, in the key's own memory, never a scope a request names. They read as they would signed in: their
///   own id, the closure pushed for them, and what is shared with the whole org.
///
/// A name that is no email that ACLs can name is a [`BadRequest`]; anyone else refused is [`Forbidden`].
async fn act_as(
    state: &State,
    who: &Principal,
    via: &SignIn,
    scope: &Scope,
    named_scope: bool,
    named: &str,
) -> Result<(Principal, SignIn)> {
    let person = auth::norm_id(named.trim());
    if !person.contains('@') || !auth::is_user_id(&person) {
        return Err(BadRequest(format!(
            "x-memstore-as names a member by their email (letters, digits and . _ - @ $ +), not {named:?}"
        ))
        .into());
    }
    if state.fixed() {
        return Ok((
            Principal::from_parts(person, who.groups().to_vec()),
            via.clone(),
        ));
    }
    let forbidden = |m: String| -> anyhow::Error { Forbidden(m).into() };
    let Some(k) = via.recorder_key() else {
        return Err(forbidden(format!(
            "{} may not act for anyone: x-memstore-as is a recorder key's",
            who.user()
        )));
    };
    let own = match &k.team {
        Some(t) => Scope::team(&k.org, t)?,
        None => Scope::org(&k.org)?,
    };
    if named_scope || *scope != own {
        return Err(forbidden(format!(
            "{} acts for {own}'s members in {own} only",
            k.user()
        )));
    }
    let store = state.store.read().unwrap().clone();
    let dir = crate::people::directory::Directory::load(&store).await?;
    if !dir.holds_member(&person, &k.org, k.team.as_deref()) {
        return Err(forbidden(format!(
            "{person} is not a member of {own} the directory holds (invited, synced or added), so {} may not act for them",
            k.user()
        )));
    }
    if state.closures.any_disabled(std::slice::from_ref(&person)) {
        return Err(forbidden(format!("{person} is disabled")));
    }
    let mut groups = state.closures.apply(&person, vec![]);
    let all = auth::acl::org_wide(&k.org);
    if !groups.contains(&all) {
        groups.push(all);
    }
    let as_via = SignIn {
        person: true,
        orgs: Some(std::collections::BTreeSet::from([k.org.clone()])),
        recorded: true,
        ..Default::default()
    };
    Ok((Principal::from_parts(person, groups), as_via))
}

/// The workspace a request to a server that identifies no one selects (`--workspaces`): its own scope, or one
/// of its teams'. Refused for an org that isn't a workspace, and for a workspace past its time to live.
async fn served_workspace(
    state: &State,
    store: &Store,
    org: Option<&str>,
    team: Option<&str>,
) -> Result<Scope> {
    let Some(ws) = org else {
        anyhow::bail!(
            "select a workspace (x-memstore-org or ?org=): this server serves workspaces"
        );
    };
    let dir = crate::people::directory::Directory::load(store).await?;
    let Some(spec) = crate::workspace::spec_of(&dir, ws) else {
        anyhow::bail!("no workspace {ws} on this server");
    };
    anyhow::ensure!(
        !spec.expired(crate::now_micros()),
        "workspace {ws} is past its time to live"
    );
    let scope = match team {
        None => Scope::org(ws)?,
        Some(t) => {
            anyhow::ensure!(
                dir.orgs[ws].teams.contains_key(t),
                "no team {t} in workspace {ws}"
            );
            Scope::team(ws, t)?
        }
    };
    state.serve(store, &scope).await?;
    state.read(&scope);
    Ok(scope)
}

/// The `/admin` ops a directory key may send (`KeyRole::Directory`): its org's view, and the changes `plan`
/// lets it make there.
const DIRECTORY_KEY_OPS: [&str; 8] = [
    "show",
    "standing",
    "add_member",
    "remove_member",
    "add_to_team",
    "remove_from_team",
    "create_team",
    "delete_team",
];

/// The `/admin` ops `serve --local`'s caller may send as the admin of its org (`SignIn::local_admin`): those on
/// the org's memory (its people's activity, advice, branches, owners and reviews, schema, offboarding). Not the
/// directory's changes (it holds no local org), the operator's, or dreams (Kubernetes jobs): those are refused
/// as not available locally.
const LOCAL_ADMIN_OPS: &[&str] = &[
    "show",
    "get_schema",
    "set_schema",
    "audit",
    "decisions",
    "activity",
    "conversation",
    "user_facts",
    "review_conversation",
    "advice_trail",
    "advice_traces",
    "branch_diff",
    "merge_branch",
    "clear_empty_sessions",
    "mark_automated_sessions",
    "name_session_tasks",
    "tag_session_repos",
    "hold_advice",
    "ratify_advice",
    "write_advice",
    "learn_advice",
    "advice_status",
    "advice_scripts",
    "set_entity_owner",
    "remove_entity_owner",
    "entity_owners",
    "list_proposals",
    "propose_branch",
    "get_proposal",
    "review_proposal",
    "entity_graph",
    "add_fact",
    "check_conflicts",
    "list_conflicts",
    "resolve_conflict",
    "dream_decisions",
    "undo_dream_decision",
    "dismiss_dream_decision",
    "apply_dream_decision",
    "dream_now",
    "forget_user",
    "forget_source",
    "export_org",
    "purge_retracted",
    "retention",
    // Facts taken back by id while the server runs (`fact_retract`): the local caller's alone.
    "retract_facts",
    // The org's keys, for the keyed port ([`Options::keyed_port`]): reader and writer keys of the whole org only.
    "create_key",
    "revoke_key",
    // What its held keys wrote, waiting for its approval (`held`).
    "held_list",
    "held_approve",
    "held_reject",
    "held_auto",
    "held_check",
];

/// The `/admin` ops a provisioner key may send ([`SignIn::provisioner`]). `set_schema` only as its handler
/// allows one: a built-in by name, on an org it created that has no schema yet.
const PROVISIONER_OPS: [&str; 7] = [
    "create_org",
    "set_auth0_org",
    "create_key",
    "set_limits",
    "set_schema",
    "show",
    "standing",
];

/// The directory a provisioner key's check on `org` reads: this server's fold when it already shows `org` as one the
/// key created, else the catalog read now. Servers' folds may be `AMPUP_MEMORY_MAX_STALENESS_MS` apart, so an org the
/// key created through another server a moment ago may not be in this one's yet; refused on that fold, the sign-up
/// service is told its own new org isn't its, and makes a second one.
async fn provisioner_directory(
    store: &Store,
    org: &str,
    key: &str,
) -> Result<crate::people::directory::Directory> {
    use crate::people::directory::Directory;
    let dir = Directory::load(store).await?;
    if dir
        .orgs
        .get(org)
        .is_some_and(|o| crate::people::directory::created_by(o, key))
    {
        return Ok(dir);
    }
    Directory::fresh(store).await
}

/// An `/admin` op's name as a slow request's line has it: one of the ops this server knows, else `admin op`.
fn op_label(op: &str) -> &'static str {
    LOCAL_ADMIN_OPS
        .iter()
        .chain(&DIRECTORY_KEY_OPS)
        .chain(&PROVISIONER_OPS)
        .chain(&["orgs", "standing"])
        .find(|o| **o == op)
        .copied()
        .unwrap_or("admin op")
}

/// What an org's directory holds, as `show {org}`'s view has it: what `show` may be asked for alone (`fields`),
/// never its usage, which counts the org's memory on its cell.
const ORG_FIELDS: &[&str] = &[
    "members",
    "teams",
    "profile",
    "provider",
    "auth0_org",
    "domains",
    "groups",
    "keys",
    "workspace",
    "settings",
    "team_settings",
    "pending",
    "signin_requests",
    "signin_approved",
    "created_by",
    "limits",
    "tenant",
    "attrs",
    "display_name",
    "aliases",
];

/// Whether an `/admin` request reads the directory alone, which is in the catalog every cell shares: `standing`,
/// and `show` of one org's `fields`. The server asked answers it, never the org's cell, so it answers while that
/// cell is down.
fn directory_read(req: &Value) -> bool {
    req["op"] == "standing" || (req["op"] == "show" && !req["fields"].is_null())
}

/// `show`'s `fields`: None when it asks for the whole view (with the org's usage); else each one named, all
/// [`ORG_FIELDS`].
fn org_fields(req: &Value) -> Result<Option<Vec<String>>> {
    use crate::people::directory::Invalid;
    let named = match &req["fields"] {
        Value::Null => return Ok(None),
        Value::Array(a) => a,
        _ => return Err(Invalid("fields is a list of the org's directory fields".into()).into()),
    };
    if req["org"].is_null() {
        return Err(Invalid("fields are one org's: name it (org)".into()).into());
    }
    let mut out = Vec::with_capacity(named.len());
    for f in named {
        match f.as_str() {
            Some("usage") => {
                return Err(Invalid(
                    "usage isn't in the directory: show without fields counts it, on the org's cell".into(),
                )
                .into());
            }
            Some(f) if ORG_FIELDS.contains(&f) => out.push(f.to_string()),
            _ => {
                return Err(Invalid(format!(
                    "{f} isn't one of an org's directory fields: {}",
                    ORG_FIELDS.join(", ")
                ))
                .into());
            }
        }
    }
    Ok(Some(out))
}

/// `view` (an org's, as `show` gives it to its caller) with only `fields` kept: what the caller may see of each,
/// as without them. No org (null) stays null.
fn only_fields(view: Value, fields: &[String]) -> Value {
    match view {
        Value::Object(mut m) => {
            m.retain(|k, _| fields.iter().any(|f| f == k));
            Value::Object(m)
        }
        v => v,
    }
}

/// `standing {org}`: what the org is held to (its limits, as `show` gives them) and whether its time ran out (a
/// trial's end), from the directory alone: no usage, which counts its memory on its cell.
fn standing(name: &str, org: Option<&crate::people::directory::Org>) -> Value {
    match org {
        Some(o) => json!({
            "org": name,
            "limits": crate::limits::limits_json(&o.limits),
            "expired": o.limits.expires_at.is_some_and(|t| t <= chrono::Utc::now()),
        }),
        None => json!({"org": name, "limits": null, "expired": null}),
    }
}

/// `show {org}`'s limits and usage: `"limits"` (each one, null where unset) and `"usage"` (this month's model tokens,
/// every server's, and the episodes the org holds), beside its view and in it.
async fn with_limits(
    store: &Store,
    name: &str,
    org: &crate::people::directory::Org,
    v: &mut Value,
) {
    let month = crate::limits::month_of(chrono::Utc::now());
    let episodes = match org_episodes_held(store, name).await {
        Ok(n) => json!(n),
        Err(e) => {
            eprintln!("show {name}: its episodes uncounted: {e:#}");
            Value::Null
        }
    };
    let limits = crate::limits::limits_json(&org.limits);
    let usage = json!({"month": month, "model_tokens": crate::limits::used(name, &month),
                       "episodes": episodes});
    v["limits"] = limits.clone();
    v["usage"] = usage.clone();
    if let Some(view) = v["view"].as_object_mut() {
        view.insert("limits".into(), limits);
        view.insert("usage".into(), usage);
    }
}

/// Each org's episodes as last counted for `show` ([`org_episodes_held`]), when, and when `show` last asked for them.
static ORG_EPISODES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, HeldCount>>> =
    std::sync::LazyLock::new(Default::default);

#[derive(Clone, Copy)]
struct HeldCount {
    counted: Instant,
    n: u64,
    shown: Option<Instant>,
}

/// The orgs whose episodes are being counted again in the background, one count of each at a time.
static COUNTING_EPISODES: std::sync::LazyLock<std::sync::Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// How old an org's episode count may be before `show` counts it again behind the answer.
const EPISODES_FRESH: Duration = Duration::from_secs(30);
/// How old an org's episode count may be and still answer `show` while it is counted again; older, `show` waits.
const EPISODES_HELD: Duration = Duration::from_secs(1800);

/// The episodes `org` holds, for `show`'s usage (a plan's page): counting them reads the catalog's list of
/// namespaces and loads each of the org's episodes tables, about half a second against a hosted catalog, on every
/// view of the page. So the last count answers while one is counted again in the background, once it is
/// [`EPISODES_FRESH`] old; a count is waited for only when there is none (the org's first `show` since this server
/// started, unless the start counted it) or it is older than [`EPISODES_HELD`]. A count, never what was counted:
/// at most one view of the page behind a write or a forget.
async fn org_episodes_held(store: &Store, org: &str) -> Result<u64> {
    let held = {
        let mut all = ORG_EPISODES.lock().unwrap();
        all.get_mut(org).map(|h| {
            h.shown = Some(Instant::now());
            *h
        })
    };
    match held {
        Some(h) if h.counted.elapsed() < EPISODES_HELD => {
            if h.counted.elapsed() >= EPISODES_FRESH {
                count_episodes_later(store, org);
            }
            Ok(h.n)
        }
        _ => count_org_episodes(store, org, true).await,
    }
}

/// Counts `org`'s episodes in the background, unless they are being counted already.
fn count_episodes_later(store: &Store, org: &str) {
    if !COUNTING_EPISODES.lock().unwrap().insert(org.into()) {
        return;
    }
    let (store, org) = (store.clone(), org.to_string());
    tokio::spawn(crate::loads::later(async move {
        if let Err(e) = count_org_episodes(&store, &org, false).await {
            eprintln!("show {org}: its episodes not counted again: {e:#}");
        }
        COUNTING_EPISODES.lock().unwrap().remove(&org);
    }));
}

/// Counts `org`'s episodes now, and holds the count for [`org_episodes_held`] (`shown`: for a `show` now).
async fn count_org_episodes(store: &Store, org: &str, shown: bool) -> Result<u64> {
    let n = crate::workspace::org_episodes(store, org).await?;
    let mut all = ORG_EPISODES.lock().unwrap();
    let was = all.get(org).and_then(|h| h.shown);
    all.insert(
        org.to_string(),
        HeldCount {
            counted: Instant::now(),
            n,
            shown: if shown { Some(Instant::now()) } else { was },
        },
    );
    Ok(n)
}

/// Counts again, in the background, the episodes of the orgs `show` asked for within `idle` whose count is
/// [`EPISODES_FRESH`] old ([`keep_warm`]): a plan's page viewed now and then never waits for one.
fn keep_counts_fresh(store: &Store, idle: Duration) {
    let due: Vec<String> = ORG_EPISODES
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, h)| {
            h.shown.is_some_and(|s| s.elapsed() < idle) && h.counted.elapsed() >= EPISODES_FRESH
        })
        .map(|(o, _)| o.clone())
        .collect();
    for org in due {
        count_episodes_later(store, &org);
    }
}

/// 421 for a request about `org`, which isn't this cell's: its own cell's servers answer it.
fn misdirected(org: &str) -> Reply {
    json_reply(
        StatusCode::MISDIRECTED_REQUEST,
        json!({"error": format!("{org} is cell {}'s, not cell {}'s", cell::of_org(org), cell::me())}),
    )
}

/// The operator's `forget_user` with no org named: the person forgotten in every org, each org's part done by
/// the cell its memory is in (here, or sent to that cell as a forget in that org). Every org is tried; one that
/// isn't done is named in a 502, with what was, and running it again finishes it (a forget is idempotent).
async fn forget_everywhere(
    state: &Arc<State>,
    who: &Principal,
    via: &SignIn,
    req: &Value,
    (method, uri, headers): (&hyper::Method, &hyper::Uri, &hyper::HeaderMap),
) -> Reply {
    let store = state.store.read().unwrap().clone();
    let dir = match crate::people::directory::Directory::fresh(&store).await {
        Ok(d) => d,
        Err(e) => {
            eprintln!("forget in every org: directory unreadable: {e:#}");
            return json_reply(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": "the directory can't be read: try again"}),
            );
        }
    };
    let (mut changes, mut forgotten, mut failed) = (vec![], serde_json::Map::new(), vec![]);
    for org in dir.orgs.keys() {
        let mut one = req.clone();
        one["org"] = json!(org);
        let body = Bytes::from(one.to_string());
        let done: Result<Value, String> = match cell::elsewhere(org) {
            true => {
                let r = cell::forward_read((org, None), method, uri, headers.clone(), body).await;
                let ok = r.status().is_success();
                let bytes = r.into_body().collect().await.map(|b| b.to_bytes());
                let v: Value = bytes
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or_default();
                match ok {
                    true => Ok(v),
                    false => Err(v["error"]
                        .as_str()
                        .unwrap_or("its cell refused")
                        .to_string()),
                }
            }
            false => directory_change(state, who, via, true, &body)
                .await
                .map_err(|e| format!("{e:#}")),
        };
        match done {
            Ok(v) => {
                changes.extend(v["changes"].as_array().cloned().unwrap_or_default());
                if let Some(f) = v["forgotten"].as_object() {
                    forgotten.extend(f.clone());
                }
            }
            Err(e) => {
                eprintln!("forget in every org: not done in {org}: {e}");
                failed.push(json!({"org": org, "error": e}));
            }
        }
    }
    match failed.is_empty() {
        true => json_reply(
            StatusCode::OK,
            json!({"changes": changes, "forgotten": forgotten}),
        ),
        false => json_reply(
            StatusCode::BAD_GATEWAY,
            json!({"error": "not forgotten in every org: run it again", "failed": failed,
                   "changes": changes, "forgotten": forgotten}),
        ),
    }
}

/// `/admin`: a directory change (`directory::Change` as JSON, plus `"dry_run": true` to only see what
/// it would do). An admin API key may do anything; a person may change the orgs they are an admin of.
async fn directory_change(
    state: &Arc<State>,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
    body: &[u8],
) -> Result<Value> {
    use crate::people::directory::{Actor, Change, Directory, Invalid, Refused, apply, plan};
    // A server that identifies no one manages nothing, but for `serve --local`'s caller, the admin of its org.
    if state.fixed() && via.local_admin.is_none() {
        return Err(Refused("this server doesn't identify callers".into()).into());
    }
    let mut req: Value =
        serde_json::from_slice(body).map_err(|_| Invalid("body is not JSON".into()))?;
    // An alias names the org it is one of (`set_names`), as it does in `x-memstore-org`: the change is checked
    // and made against that org. Not when creating one, where the name is the new org's own (and refused if it
    // is an alias).
    if !matches!(req["op"].as_str(), Some("create_org" | "create_workspace"))
        && let Some(named) = req["org"].as_str().map(str::to_string)
    {
        let store = state.store.read().unwrap().clone();
        if let Some(org) = store
            .directory_behind()
            .await?
            .dir
            .org_named(&named)
            .filter(|o| *o != named)
        {
            req["org"] = json!(org);
        }
    }
    // The op, for a slow request's line: what it went on to wait on is marked after it.
    crate::phases::mark(op_label(req["op"].as_str().unwrap_or_default()));
    // A provisioner key's ops, and nothing else, whatever comes below: what each may change is
    // `directory::provisioner_may`'s, and `show` only an org it created.
    if let Some(key) = &via.provisioner {
        let op = req["op"].as_str().unwrap_or_default();
        if !PROVISIONER_OPS.contains(&op) {
            return Err(Refused(format!(
                "a provisioner key may {} only, not {op:?}",
                PROVISIONER_OPS.join(", ")
            ))
            .into());
        }
        if op == "show" || op == "standing" {
            // `fields` and `standing` read the directory alone: no usage counted.
            let fields = match op {
                "show" => org_fields(&req)?,
                _ => None,
            };
            if op == "show" && fields.is_none() {
                *state.shown_at.lock().unwrap() = Some(Instant::now());
            }
            let org = req["org"].as_str().unwrap_or_default();
            let store = state.store.read().unwrap().clone();
            let dir = provisioner_directory(&store, org, key).await?;
            return match dir.orgs.get(org) {
                Some(o) if crate::people::directory::created_by(o, key) => match (op, fields) {
                    ("standing", _) => Ok(standing(org, Some(o))),
                    (_, Some(f)) => Ok(json!({"view": only_fields(json!(o), &f)})),
                    _ => {
                        let mut v = json!({"view": o});
                        with_limits(&store, org, o, &mut v).await;
                        Ok(v)
                    }
                },
                _ => Err(Refused(format!(
                    "a provisioner key reads only the orgs it created, and {org:?} is not one"
                ))
                .into()),
            };
        }
    }
    if let Some(local) = &via.local_admin {
        // An op names the local org, or none, which is the local org.
        if let Some(m) = req.as_object_mut()
            && m.get("org").is_none_or(Value::is_null)
        {
            m.insert("org".into(), json!(local));
        }
        // The directory holds no local org (no people, teams, keys or settings to change), there is no operator's
        // catalog of orgs, and no Kubernetes to run dream jobs.
        if !LOCAL_ADMIN_OPS.contains(&req["op"].as_str().unwrap_or_default()) {
            return Err(Refused(format!(
                "{:?} isn't available on a local server (serve --local): its one caller manages the memory it serves and its keys, not a directory of people, teams and settings, an operator's orgs or dream jobs",
                req["op"].as_str().unwrap_or_default()
            ))
            .into());
        }
        // Its keys are for its keyed port, which reads and writes the org's memory as its one caller does; a held
        // reader key's writes wait there for its approval (`held`).
        if req["op"] == "create_key"
            && (!matches!(req["role"].as_str(), None | Some("reader" | "writer"))
                || !req["team"].is_null()
                || req["personal"] == true
                || req["sources"]
                    .as_array()
                    .map_or(!req["sources"].is_null(), |a| !a.is_empty()))
        {
            return Err(Refused(
                "a local server's keys read (reader, held or not) or read and write (writer) its whole memory on its keyed port: no team, sources or personal key".into(),
            )
            .into());
        }
    }
    // A held key's writes wait in a local server's held queue: no other server keeps one.
    if req["op"] == "create_key" && !req["held"].is_null() && req["held"] != false {
        if via.local_admin.is_none() || state.held.is_none() {
            return Err(Refused(
                "a held key is a local server's (serve --local), whose caller approves what it writes".into(),
            )
            .into());
        }
        if req["held"] != true {
            return Err(Invalid("held is true or false".into()).into());
        }
    }
    if let Some(k) = &via.key {
        // A directory key (a SCIM bridge's) manages its org's members and teams, and sees the org: `plan`
        // holds it to its own org and to members who aren't admins. Every other key manages nothing.
        let op = req["op"].as_str().unwrap_or_default();
        let msg = match k.role {
            crate::people::directory::KeyRole::Directory => {
                if DIRECTORY_KEY_OPS.contains(&op) {
                    None
                } else {
                    Some(format!(
                        "{} is a directory key: it may {} only; {op:?} needs an org admin",
                        k.user(),
                        DIRECTORY_KEY_OPS.join(", ")
                    ))
                }
            }
            _ => Some(format!(
                "{} is a service key: it reads (or writes) memory, it doesn't manage the org",
                k.user()
            )),
        };
        if let Some(msg) = msg {
            return Err(Refused(msg).into());
        }
    }
    let store = state.store.read().unwrap().clone();
    // What a local server's held keys wrote, waiting for its caller's approval (`held`).
    if matches!(
        req["op"].as_str(),
        Some("held_list" | "held_approve" | "held_reject" | "held_auto" | "held_check")
    ) {
        return held::admin(state, &store, who, via, &req).await;
    }
    // A platform's template for its tenants: the operator's to set for any platform (a platform key sets its own,
    // through `tenants`).
    if matches!(
        req["op"].as_str(),
        Some("get_tenant_template" | "set_tenant_template")
    ) {
        if !superuser {
            return Err(Refused(format!(
                "{} may not set a platform's tenant template (an admin key or the platform's own key may)",
                who.user()
            ))
            .into());
        }
        let platform = req["platform"].as_str().unwrap_or_default().to_string();
        return tenants::template_op(state, who.user(), &platform, true, &req).await;
    }
    if req["op"] == "decisions" {
        return decision_ops::handle(state, &store, who, via, &req)
            .await
            .map_err(|e| match e.is::<Invalid>() {
                true => e,
                false => Refused(format!("{e:#}")).into(),
            });
    }
    if matches!(
        req["op"].as_str(),
        Some(
            "dream_decisions"
                | "undo_dream_decision"
                | "dismiss_dream_decision"
                | "apply_dream_decision"
                | "dream_now"
        )
    ) {
        return dream_review::handle(state, &store, who, via, &req)
            .await
            .map_err(|e| match e.is::<Invalid>() {
                true => e,
                false => Refused(format!("{e:#}")).into(),
            });
    }
    if matches!(
        req["op"].as_str(),
        Some(
            "set_entity_owner"
                | "remove_entity_owner"
                | "entity_owners"
                | "list_proposals"
                | "propose_branch"
                | "get_proposal"
                | "review_proposal"
                | "entity_graph"
                | "add_fact"
                | "check_conflicts"
                | "list_conflicts"
                | "resolve_conflict"
        )
    ) {
        // A malformed request stays one (400); anything else is refused (403) with its reason.
        return governance::handle(&store, who, via, &req)
            .await
            .map_err(|e| match e.is::<Invalid>() {
                true => e,
                false => Refused(format!("{e:#}")).into(),
            });
    }
    if req["op"] == "set_schema" {
        // Type an org's memory with a built-in schema or one given inline; never a path on this server.
        let org = req["org"].as_str().unwrap_or_default();
        let dir = match &via.provisioner {
            Some(key) => provisioner_directory(&store, org, key).await?,
            None => Directory::load(&store).await?,
        };
        if let Some(key) = &via.provisioner {
            // A sign-up service gives the orgs it created a starting schema, as it gives them their limits: a
            // built-in by name, never one written by the caller, never proposed, and never over a schema the
            // org has (its admins' to change), which `if_unset` below keeps.
            let refused =
                |why: &str| -> anyhow::Error { Refused(format!("a provisioner key {why}")).into() };
            if !dir
                .orgs
                .get(org)
                .is_some_and(|o| crate::people::directory::created_by(o, key))
            {
                return Err(refused(&format!(
                    "sets the schema of only the orgs it created, and {org:?} is not one"
                )));
            }
            if !req["schema"].is_string() {
                return Err(refused("sets a built-in schema, by name, only"));
            }
            if req["propose"] == true || req["breaking"] == true {
                return Err(refused(
                    "sets a new org's first schema, and proposes no change",
                ));
            }
        } else if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not change org {org} (only its admins may)",
                who.user()
            ))
            .into());
        }
        let schema = match &req["schema"] {
            Value::String(name) => crate::query::schema::builtin(name)
                .ok_or_else(|| Invalid(format!("no built-in schema {name}")))
                .and_then(|j| {
                    crate::query::schema::Schema::parse(j).map_err(|e| Invalid(e.to_string()))
                })?,
            v @ Value::Object(_) => crate::query::schema::Schema::parse(&v.to_string())
                .map_err(|e| Invalid(format!("schema: {e}")))?,
            _ => return Err(Invalid("schema is a built-in name or a schema object".into()).into()),
        };
        let scope = Scope::org(org).map_err(|e| Invalid(e.to_string()))?;
        // A dry run makes every check the set would (the schema, its version, a breaking change against
        // the org's schema now) and commits nothing.
        let dry_run = req["dry_run"] == true;
        let named = |s: &crate::query::schema::Schema| format!("{} v{}", s.name, s.version);
        // `if_unset` (always, for a provisioner key): an org that has a schema keeps it, and the answer says so.
        // A default applied at sign-up, or to orgs made before it, then never replaces what an admin chose, and
        // sending it again commits nothing (each set is a new version).
        if (req["if_unset"] == true || via.provisioner.is_some())
            && let Some(have) = store.schema(&scope, MAIN).await?
        {
            let kept = format!("{org} memory keeps schema {}", named(&have));
            return Ok(json!({"changes": [], "kept": kept, "dry_run": dry_run}));
        }
        let owned = crate::schema_change::owned(&store, &scope)
            .await
            .map_err(|e| Refused(format!("{e:#}")))?;
        if req["propose"] == true {
            // Where entities have owners: staged on a branch (`branch`, else one named for the schema) and proposed
            // to them as the caller. `breaking` allows a breaking change, as main would take it: at a higher version.
            let branch = req["branch"]
                .as_str()
                .filter(|b| !b.is_empty())
                .map_or_else(|| crate::schema_change::branch_for(&schema), String::from);
            let breaking = req["breaking"] == true;
            let refused = |e: anyhow::Error| Refused(format!("{e:#}"));
            if !owned {
                return Err(Refused(format!(
                    "no entity of {org} has an owner, so there is no one to review its schema: set it without propose"
                ))
                .into());
            }
            if dry_run {
                store
                    .check_schema(&scope, MAIN, &schema, breaking)
                    .await
                    .map_err(refused)?;
                let change = format!(
                    "{org} memory would propose schema {} on branch {branch}",
                    named(&schema)
                );
                return Ok(json!({"changes": [change], "dry_run": true}));
            }
            let (_, review) = crate::schema_change::propose(
                &store,
                &scope,
                &branch,
                &as_member(who, org),
                &schema,
                breaking,
            )
            .await
            .map_err(refused)?;
            let change = format!(
                "{org} memory: schema {} proposed on branch {branch}",
                named(&schema)
            );
            return Ok(
                json!({"changes": [change], "dry_run": false, "branch": branch,
                             "proposal": review}),
            );
        }
        if owned {
            return Err(Refused(format!(
                "entities in {org} have owners, and a schema change needs their approval: send set_schema again with \
                 \"propose\": true (and \"breaking\": true for a breaking change at a higher version) to stage it on \
                 a branch and propose it. An owner's approval, or an org admin's for all of them, publishes it."
            ))
            .into());
        }
        let was = store
            .check_schema(&scope, MAIN, &schema, false)
            .await
            .map_err(|e| Refused(format!("{e:#}")))?;
        if !dry_run {
            store
                .set_schema(&scope, MAIN, who.user(), &schema, false)
                .await
                .map_err(|e| Refused(format!("{e:#}")))?;
        }
        let mut change = format!(
            "{org} memory uses schema {} v{}",
            schema.name, schema.version
        );
        if let Some(w) = was {
            change += &format!(" (was {} v{})", w.name, w.version);
        }
        return Ok(json!({"changes": [change], "dry_run": dry_run}));
    }
    if req["op"] == "snapshot" || req["op"] == "check_directory" {
        // The whole directory: the operator's alone.
        if !superuser {
            let msg = format!(
                "{} may not snapshot or check the directory (an admin key may)",
                who.user()
            );
            return Err(Refused(msg).into());
        }
        if req["op"] == "snapshot" {
            let snap = store.snapshot_directory(who.user()).await?;
            return Ok(json!({"snapshot": {"events": snap.events, "at": snap.at}}));
        }
        let check = store.check_directory().await?;
        let folded = store.directory().await?;
        return Ok(json!({"check": check, "agrees": check.problems.is_empty(),
                         "loaded": {"events": folded.events, "from_snapshot": folded.snapshot_events}}));
    }
    if req["op"] == "orgs" {
        // Every org on this server, each with what an operator's list of orgs shows: its member count, its admins
        // and its Auth0 org. The operator's alone (an admin key, an Auth0 operator), as `show` lists every org to
        // them only. Answered here from the directory requests are signed in by, never by an org's cell: it reads
        // no org's memory, no key usage and no episode count, so one call costs the same however many orgs there are.
        if !superuser && !via.operator {
            return Err(Refused(format!(
                "{} may not list every org (only the operator may)",
                who.user()
            ))
            .into());
        }
        let folded = store.directory_behind().await?;
        crate::phases::mark("directory read");
        let orgs: Vec<Value> = folded
            .dir
            .orgs
            .iter()
            .map(|(name, o)| {
                let admins: Vec<&String> = o
                    .members
                    .iter()
                    .filter(|(_, r)| **r == crate::people::directory::Role::Admin)
                    .map(|(m, _)| m)
                    .collect();
                json!({"org": name, "members": o.members.len(), "admins": admins,
                       "auth0_org": o.auth0_org})
            })
            .collect();
        return Ok(json!({ "orgs": orgs }));
    }
    if req["op"] == "show" || req["op"] == "standing" {
        // `fields`: only those of the org's view, from the directory alone (`directory_read`): its keys' last uses
        // only when its keys are asked for, and never its usage. `standing`: its limits, from the directory alone.
        let fields = match req["op"] == "show" {
            true => org_fields(&req)?,
            false => None,
        };
        let keys = req["op"] == "show"
            && fields
                .as_ref()
                .is_none_or(|f| f.iter().any(|f| f == "keys"));
        if keys {
            *state.shown_at.lock().unwrap() = Some(Instant::now());
        }
        // An admin key and an operator see every org; a person sees the orgs they belong to. A read, decided by the
        // directory requests are signed in by (`Directory::behind`): this server's own changes show at once. With
        // `fresh`, the directory as the catalog holds it now: a read that follows a change made through another
        // server (the org's own cell) sees it, where the held one may trail it by a few seconds.
        let dir = match req["fresh"] == true {
            true => Directory::fresh(&store).await?,
            false => Directory::behind(&store).await?,
        };
        crate::phases::mark("directory read");
        let dir = match keys {
            true => {
                let dir = dir.with_usage(&state.key_usage(&store).await);
                crate::phases::mark("key usage read");
                dir
            }
            false => dir,
        };
        let access = dir.access(who.user(), via);
        let mine = |o: &str| superuser || via.operator || access.contains_key(o);
        // The whole org: the operator, its admins (a person: a file key in an admin's name manages nothing),
        // and its directory key (a SCIM bridge syncs its members). Anyone else in it sees themselves.
        let whole = |o: &str| {
            superuser
                || via.operator
                || access.get(o).is_some_and(|a| {
                    via.directory_key().is_some() || a.role == crate::people::directory::Role::Admin
                })
        };
        if req["op"] == "standing" {
            // Whoever sees the org's limits in `show`: its whole view's readers. A member who isn't an admin sees
            // themselves there, without them.
            let o = req["org"]
                .as_str()
                .ok_or_else(|| Invalid("standing is one org's: name it (org)".into()))?;
            return match (whole(o), mine(o)) {
                (true, _) => Ok(standing(o, dir.orgs.get(o))),
                (false, true) => Err(Refused(format!(
                    "{} may not read org {o}'s standing (only its admins may)",
                    who.user()
                ))
                .into()),
                (false, false) => {
                    Err(Refused(format!("{} is not a member of org {o}", who.user())).into())
                }
            };
        }
        return Ok(match req["org"].as_str() {
            None => json!({"view": dir.orgs.keys().filter(|o| mine(o)).collect::<Vec<_>>()}),
            Some(o) if whole(o) => match &fields {
                Some(f) => json!({"view": only_fields(json!(dir.orgs.get(o)), f)}),
                None => {
                    let mut v = json!({"view": dir.orgs.get(o)});
                    if let Some(org) = dir.orgs.get(o) {
                        with_limits(&store, o, org, &mut v).await;
                        crate::phases::mark("usage counted");
                    }
                    v
                }
            },
            Some(o) if mine(o) => match (dir.orgs.get(o), access.get(o)) {
                (Some(org), Some(a)) => {
                    let view = org.member_view(who.user(), a);
                    json!({"view": match &fields {
                        Some(f) => only_fields(view, f),
                        None => view,
                    }})
                }
                _ => json!({"view": null}),
            },
            Some(o) => {
                return Err(Refused(format!("{} is not a member of org {o}", who.user())).into());
            }
        });
    }
    if req["op"] == "get_schema" {
        // The schema an org's memory is typed with, on `branch` (main unless named), and with `history` every
        // version committed there, oldest first. Members read it as they read the org's memory: it holds no
        // memory, only the types and what the `extract` section names.
        let org = req["org"].as_str().unwrap_or_default();
        let dir = Directory::load(&store).await?;
        if !superuser && !via.operator && !dir.access(who.user(), via).contains_key(org) {
            return Err(Refused(format!("{} is not a member of org {org}", who.user())).into());
        }
        let scope = Scope::org(org).map_err(|e| Invalid(e.to_string()))?;
        let branch = req["branch"].as_str().unwrap_or(MAIN);
        let schema = store.schema(&scope, branch).await?;
        let mut out = json!({"schema": schema.as_deref()});
        if req["history"] == true {
            let history = store.schema_history(&scope, branch).await?;
            out["history"] = json!(history.iter().map(|s| &**s).collect::<Vec<_>>());
        }
        return Ok(out);
    }
    // A key's hash is computed here from the key, never taken from the client (see `Change::CreateKey`).
    if req["op"] == "create_key" && req.get("sha256").is_some() {
        let msg = "a new key's hash is computed by the server: send the key itself (`ampup-memory apikey create`)";
        return Err(Refused(msg.into()).into());
    }
    if req["op"] == "audit" && req["operator"] == true {
        // The rows of no org (anonymous callers, outsiders): the operator's admin key alone. Not an org
        // admin (these are other orgs' outsiders, and anyone's probes), not a key of any kind.
        if !superuser || via.key.is_some() || via.person {
            return Err(Refused(format!(
                "{} may not read the operator's audit (only the operator's admin key may)",
                who.user()
            ))
            .into());
        }
        let (since, kind) = audit_window(&req)?;
        if let Err(e) = state.audit.flush_for_read(&store).await {
            eprintln!("audit: events not written yet (kept, retried): {e:#}");
        }
        let mut warnings = vec![];
        if state.audit.failing() {
            warnings
                .push("this server's latest events aren't written yet (kept, retried)".to_string());
        }
        let (events, more) =
            audit::collect_operator(&store, since, kind, state.audit.buffered()).await?;
        warnings.extend(more);
        let events: Vec<Value> = events.iter().map(|e| e.to_json()).collect();
        return Ok(json!({"org": null, "events": events, "warnings": warnings}));
    }
    if req["op"] == "support_event" {
        // The deployment agent's record of a support session (`crate::agent::support`): appended to the
        // audit, never changed or read back through this op. The operator's admin key alone (the agent
        // holds it, `AMPUP_MEMORY_AGENT_ADMIN_KEY_FILE`): not a person, not a key of any kind.
        if !superuser || via.key.is_some() || via.person {
            return Err(Refused(format!(
                "{} may not write support events (only the operator's admin key may)",
                who.user()
            ))
            .into());
        }
        // A shape outside the closed one is a bad request (400), not a refusal.
        let e = audit::SupportEvent::from_json(&req["event"])?;
        if !state.audit.support(&e) {
            anyhow::bail!("the audit buffer is full");
        }
        // Written now, not with the next batch: a support session is rare, and it's what the audit is for.
        if let Err(err) = state.audit.flush(&store).await {
            eprintln!("audit: support event not written yet (kept, retried): {err:#}");
        }
        eprintln!("audit: support event {}", e.describe());
        return Ok(json!({"recorded": true}));
    }
    if req["op"] == "audit" {
        // An org's audit: its admins (signed in so they count there) and the operator, no one else. A file
        // key is a service key too, whoever it acts as.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not read org {org}'s audit (only its admins may)",
                who.user()
            ))
            .into());
        }
        let (since, kind) = audit_window(&req)?;
        // This server writes its buffer (at most every few seconds); what is still buffered shows too.
        let mut warnings = vec![];
        if let Err(e) = state.audit.flush_for_read(&store).await {
            eprintln!("audit: events not written yet (kept, retried): {e:#}");
        }
        if state.audit.failing() {
            warnings
                .push("this server's latest events aren't written yet (kept, retried)".to_string());
        }
        let buffered = state.audit.buffered();
        let (events, more) = audit::collect(&store, org, since, kind, buffered).await?;
        warnings.extend(more);
        let events: Vec<Value> = events.iter().map(|e| e.to_json()).collect();
        return Ok(json!({"org": org, "events": events, "warnings": warnings}));
    }
    if req["op"] == "renote" {
        // Notes again from what people said (`crate::note_facts::renote`): keeps a scope's people's notes again
        // from their sessions, then deletes its old notes (no fact of their own, or written before
        // `written_before`). Rewrites everyone's notes, so the operator alone, and a dry run unless `dry_run` is
        // false.
        if !superuser {
            return Err(Refused(format!(
                "{} may not renote (only the operator may)",
                who.user()
            ))
            .into());
        }
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        let dry_run = req["dry_run"].as_bool() != Some(false);
        // Notes written before this (RFC 3339) are old too, whatever their fact.
        let before = match req["written_before"].as_str() {
            None => None,
            Some(t) => Some(
                chrono::DateTime::parse_from_rfc3339(t)
                    .map_err(|_| Invalid("written_before is an RFC 3339 time".into()))?
                    .timestamp_micros(),
            ),
        };
        // A sample: one person's sessions, their first `limit`; `preview` writes nothing and answers what each
        // would keep beside the person's notes now.
        let which = crate::note_facts::Renote {
            person: req["person"].as_str().map(String::from),
            limit: req["limit"].as_u64().map(|n| n as usize),
            preview: req["preview"].as_bool() == Some(true),
        };
        let r = crate::note_facts::renote(&store, &scope, who.user(), before, dry_run, which)
            .await
            .map_err(|e| Invalid(format!("{e:#}")))?;
        // Counts only: a preview's notes never reach the log.
        eprintln!(
            "renote: {} on {scope} (dry run: {dry_run}): {} old notes, {} sessions of {} people{}",
            who.user(),
            r.old_notes,
            r.sessions,
            r.people,
            if r.preview.is_some() {
                ", previewed"
            } else {
                ""
            }
        );
        return Ok(json!({"scope": scope.to_string(), "dry_run": dry_run, "renoted": r}));
    }
    if req["op"] == "advice_traces" {
        // The conversations people asked for advice in, every word and tool result of them, to train an advice
        // model on: the org's admins (and the operator), never a service key. What was kept stays theirs to read
        // after the org stops keeping more, until forgotten.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not read org {org}'s advice traces (only its admins may)",
                who.user()
            ))
            .into());
        }
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        let offset = req["offset"].as_u64().unwrap_or(0) as usize;
        let limit = req["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
        eprintln!("advice_traces: {} read {scope}'s from {offset}", who.user());
        let mut v = crate::advice_traces::export(&store, &scope, offset, limit).await?;
        v["org"] = json!(org);
        v["scope"] = json!(scope.to_string());
        return Ok(v);
    }
    if req["op"] == "conversation" && !superuser && via.key.is_none() {
        // A person reads the transcript of a session of their own (the advice page links each one), as its admins
        // read anyone's: signed in, never a service key, whatever the org's activity setting.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        if !(dir.is_admin(who.user(), via, org) && dir.shows_activity(org)) {
            let team = req["team"].as_str().filter(|t| !t.is_empty());
            let scope = dir
                .resolve(who.user(), via, Some(org), team)
                .map_err(|e| Refused(format!("{e:#}")))?;
            let id = req["id"].as_str().unwrap_or_default();
            let log = crate::qa_log::list(&store, &scope, None).await?;
            // Runs imported as the org's (`crate::runs::import`) are no person's activity: its admins read them
            // whatever the activity setting.
            let admin = dir.is_admin(who.user(), via, org);
            let theirs = log.iter().any(|l| {
                l.answer_id == id
                    && (l.asker == who.user() || (admin && crate::runs::is_import(&l.asker)))
            });
            let found = match theirs {
                true => crate::activity::transcript(&store, &scope, &log, id).await?,
                false => None,
            };
            let Some(mut v) = found else {
                return Err(Refused(format!(
                    "{} may read only their own sessions in org {org} (its admins read everyone's)",
                    who.user()
                ))
                .into());
            };
            eprintln!(
                "conversation: {} read their own {id} in {scope}",
                who.user()
            );
            v["org"] = json!(org);
            v["scope"] = json!(scope.to_string());
            return Ok(v);
        }
    }
    if req["op"] == "activity" || req["op"] == "conversation" || req["op"] == "user_facts" {
        // Each person's activity in the org's memory (or a team's), every word of it, one entry's transcript
        // (`conversation`, by `id`), and the facts from what one person wrote or said (`user_facts`, those the
        // admin may read): its admins (and the operator), unless the org turned it off. Never a service key: what
        // people asked is theirs and their admins' alone.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        // Reads, decided by the directory requests are signed in by (`Directory::behind`).
        let dir = Directory::behind(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not read org {org}'s activity (only its admins may)",
                who.user()
            ))
            .into());
        }
        if !dir.shows_activity(org) {
            return Err(Refused(format!(
                "org {org} keeps each person's activity to themselves (its activity setting is off)"
            ))
            .into());
        }
        // A team is isolated from the rest of its org, its admins included: only its own readers.
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        // The activity page: kept per reader and what they asked for, by memory state and the answer log
        // (`activity_kept`).
        if req["op"] == "activity" && req["id"].is_string() {
            // One entry whole, as a page opens it (the page listed it light).
            let id = req["id"].as_str().unwrap_or_default();
            let log =
                crate::qa_log::list_where(&store, &scope, None, |l| l.answer_id == id).await?;
            let one = crate::activity::one(&log, id);
            return Ok(json!({"org": org, "scope": scope.to_string(),
                             "entries": one.into_iter().collect::<Vec<_>>()}));
        }
        if req["op"] == "activity" {
            let mut v = activity_kept(&store, &scope, who, &req).await?;
            if req["light"] == true {
                crate::activity::light(&mut v);
            }
            v["org"] = json!(org);
            v["scope"] = json!(scope.to_string());
            return Ok(v);
        }
        // A page of the log: read through the last visibility state with what was recorded since, never waiting
        // for a build of what was just written.
        let log = crate::qa_log::list(&store, &scope, None).await?;
        let mut v = if req["op"] == "conversation" {
            let id = req["id"].as_str().unwrap_or_default();
            let Some(v) = crate::activity::transcript(&store, &scope, &log, id).await? else {
                return Err(Refused(format!("no entry {id:?} in {scope}'s answer log")).into());
            };
            eprintln!("conversation: {} read {id} in {scope}", who.user());
            v
        } else {
            // `user_facts`.
            let user = req["user"].as_str().map(str::trim).unwrap_or_default();
            if user.is_empty() {
                anyhow::bail!("user_facts needs the person's id (user)");
            }
            let limit = req["limit"].as_u64().unwrap_or(100).clamp(1, 500) as usize;
            // A query keeps the facts naming any of its words (of three letters or more), those naming the most
            // first; without one, all of them, newest first.
            let query = req["query"].as_str().unwrap_or_default().to_lowercase();
            let words: Vec<&str> = query
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| w.chars().count() >= 3)
                .collect();
            let also = crate::activity::transcripts_of(&log, user);
            let (facts, _) = store
                .facts_from(&scope, &as_member(who, org), user, &also, usize::MAX)
                .await?;
            let mut hits: Vec<(usize, &crate::Fact)> = facts
                .iter()
                .map(|f| {
                    let text = format!("{} {} {}", f.entity, f.predicate, f.value).to_lowercase();
                    (words.iter().filter(|w| text.contains(**w)).count(), f)
                })
                .filter(|(n, _)| words.is_empty() || *n > 0)
                .collect();
            hits.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
            let hits: Vec<&crate::Fact> = hits.into_iter().map(|(_, f)| f).collect();
            let shown: Vec<Value> = hits
                .iter()
                .take(limit)
                .map(|f| crate::browse::fact_json(f))
                .collect();
            json!({"user": user, "facts": shown, "more": hits.len() > limit, "conversations": also.len()})
        };
        v["org"] = json!(org);
        v["scope"] = json!(scope.to_string());
        return Ok(v);
    }
    if req["op"] == "review_conversation" {
        // A reviewer's +1 or -1 on one run or ended session (`id`), whoever recorded it, a -1 with what went wrong
        // (`crate::qa_log::review`): those who may read it as `conversation` does (the org's admins, or the
        // operator, where the org shows people's activity), never a service key.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not review org {org}'s sessions (only its admins may)",
                who.user()
            ))
            .into());
        }
        if !dir.shows_activity(org) {
            return Err(Refused(format!(
                "org {org} keeps each person's activity to themselves (its activity setting is off)"
            ))
            .into());
        }
        // A team is isolated from the rest of its org, its admins included: only its own readers.
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        if !cell::mine(&scope) {
            return Err(Refused(format!(
                "{org} is served by its own cell: select it (?org={org} or x-memstore-org) to review its sessions"
            ))
            .into());
        }
        let id = req["id"].as_str().unwrap_or_default();
        let Some(reward) = req["reward"].as_f64() else {
            return Err(Invalid("reward is 1 or -1".into()).into());
        };
        let l = crate::qa_log::review(
            &store,
            &scope,
            who.user(),
            id,
            reward,
            req["reason"].as_str(),
        )
        .await
        .map_err(|e| match e.downcast_ref::<crate::qa_log::Refused>() {
            Some(r) => Refused(r.0.clone()).into(),
            None => e,
        })?;
        eprintln!("review: {} gave {id} in {scope} {reward:+}", who.user());
        return Ok(json!({"org": org, "scope": scope.to_string(), "id": id,
                         "reward": l.reward, "reward_reason": l.reward_reason}));
    }
    if req["op"] == "advice_trail" {
        // Where each of the team's notes was proposed, used and validated: who ran what, so the org's admins
        // alone (and the operator), and only where the org shows people's activity.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not read org {org}'s advice trail (only its admins may)",
                who.user()
            ))
            .into());
        }
        if !dir.shows_activity(org) {
            return Err(Refused(format!(
                "org {org} keeps each person's activity to themselves (its activity setting is off)"
            ))
            .into());
        }
        // A team is isolated from the rest of its org, its admins included: only its own readers.
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        // Only the categories' names (a picker's), without the trail's read of every session.
        let mut v = match req["categories_only"] == true {
            true => crate::advice::categories(&store, &scope, who).await?,
            false => {
                let light = req["light"] == true;
                crate::advice::trail(&store, &scope, who, req["key"].as_str(), light).await?
            }
        };
        v["org"] = json!(org);
        v["scope"] = json!(scope.to_string());
        return Ok(v);
    }
    if req["op"] == "advice_scripts" {
        // The scripts advice learned (`crate::advice_scripts`), the team's and each person's, with the transcripts
        // each rests on and its Freshness: they quote people's code, so the org's admins alone (and the operator),
        // and only where the org shows people's activity, as for the advice trail.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not read org {org}'s advice scripts (only its admins may)",
                who.user()
            ))
            .into());
        }
        if !dir.shows_activity(org) {
            return Err(Refused(format!(
                "org {org} keeps each person's activity to themselves (its activity setting is off)"
            ))
            .into());
        }
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        let mut v = crate::advice_scripts::list(&store, &scope).await?;
        v["org"] = json!(org);
        return Ok(v);
    }
    if req["op"] == "advice_status" {
        // Where the team's advice learning stands: counts of runs and notes, the learn under way and the last one,
        // no one's runs. The org's admins (and the operator), as for `learn_advice`; a team's only for its readers.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not read org {org}'s advice status (only its admins may)",
                who.user()
            ))
            .into());
        }
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        // The server doing the background writing for the scope's cell, which learns there.
        let writer = state.writer.holds() && cell::mine(&scope);
        let mut v = crate::advice_loop::status(&store, &scope, writer).await?;
        v["org"] = json!(org);
        v["scope"] = json!(scope.to_string());
        return Ok(v);
    }
    if req["op"] == "branch_diff" || req["op"] == "merge_branch" {
        // A branch of the org's memory (or a team's) against main: what each changed since the branch was made and
        // the keys both changed differently, and merging it into main once none are left. Its admins (and the
        // operator), and a team's only for its readers.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not read or merge org {org}'s branches (only its admins may)",
                who.user()
            ))
            .into());
        }
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        let branch = req["branch"].as_str().unwrap_or_default();
        if branch.is_empty() || branch == crate::MAIN {
            return Err(Invalid("branch must name a branch other than main".into()).into());
        }
        if req["op"] == "branch_diff" {
            let d = store
                .branch_diff(&scope, branch)
                .await
                .map_err(|e| Refused(format!("{e:#}")))?;
            // Each conflict's values on both sides, those the admin may read: what the key's owner decides between.
            let values: Vec<Value> = store
                .conflict_values(&scope, branch, &as_member(who, org))
                .await
                .map_err(|e| Refused(format!("{e:#}")))?
                .into_iter()
                .map(|c| {
                    json!({"key": c.key, "main": c.main, "branch": c.branch,
                           "main_hidden": c.main_hidden, "branch_hidden": c.branch_hidden})
                })
                .collect();
            return Ok(
                json!({"org": org, "scope": scope.to_string(), "branch": branch,
                             "main_changed": d.main_changed, "branch_changed": d.branch_changed, "branch_commits": d.branch_commits,
                             "conflicts": d.conflicts, "conflict_values": values}),
            );
        }
        // The side kept for each conflicting key (`{"<entity>.<predicate>": "main" | "branch"}`): every conflict
        // needs one. The other side's facts for the key end as of the merge.
        let mut keep = std::collections::BTreeMap::new();
        if let Some(m) = req["keep"].as_object() {
            for (k, v) in m {
                let side = match v.as_str() {
                    Some("main") => crate::Side::Main,
                    Some("branch") => crate::Side::Branch,
                    _ => anyhow::bail!("keep[{k:?}] is \"main\" or \"branch\""),
                };
                keep.insert(k.clone(), side);
            }
        } else if !req["keep"].is_null() {
            anyhow::bail!("keep maps each conflicting key to \"main\" or \"branch\"");
        }
        let commit = store
            .merge_resolving(&scope, branch, who.user(), &keep)
            .await
            .map_err(|e| Refused(format!("{e:#}")))?;
        eprintln!(
            "merge: {} merged {branch:?} into main of {scope}, resolving {} conflict(s)",
            who.user(),
            keep.len()
        );
        return Ok(
            json!({"org": org, "scope": scope.to_string(), "branch": branch, "merged": commit}),
        );
    }
    if req["op"] == "clear_empty_sessions"
        || req["op"] == "mark_automated_sessions"
        || req["op"] == "name_session_tasks"
        || req["op"] == "tag_session_repos"
    {
        // Sessions that ended with nothing asked and nothing kept, ended `empty` as they would end now
        // (`crate::sessions::clear_empty`), the sessions `ids` names marked automated, out of advice
        // (`crate::sessions::mark_automated`), or taskless ones named by their transcript's first ask, into advice
        // (`crate::sessions::name_tasks`): the org's admins (or the operator). A dry run (the default) counts them.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not change org {org}'s sessions (only its admins may)",
                who.user()
            ))
            .into());
        }
        // Its counts per person are activity: not where the org keeps that to each person.
        if !dir.shows_activity(org) {
            return Err(Refused(format!(
                "org {org} keeps each person's activity to themselves (its activity setting is off)"
            ))
            .into());
        }
        // A team is isolated from the rest of its org, its admins included: only its own readers.
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        if !cell::mine(&scope) {
            return Err(Refused(format!(
                "{org} is served by its own cell: select it (?org={org} or x-memstore-org) to clear its sessions"
            ))
            .into());
        }
        let dry_run = req["dry_run"].as_bool() != Some(false);
        let counts = if req["op"] == "clear_empty_sessions" {
            crate::sessions::clear_empty(&store, &scope, who.user(), dry_run).await?
        } else if req["op"] == "name_session_tasks" {
            crate::sessions::name_tasks(&store, &scope, who.user(), dry_run).await?
        } else if req["op"] == "tag_session_repos" && !superuser {
            // It reads every person's remembered sources (`crate::sessions::tag_repos`): the operator's alone.
            return Err(Refused(format!(
                "{} may not tag org {org}'s sessions with their repositories (only the platform's operators may)",
                who.user()
            ))
            .into());
        } else if req["op"] == "tag_session_repos" {
            // Ended sessions given the repository their hook remembered them under
            // (`crate::sessions::tag_repos`), so advice learned from them is served in that repository.
            crate::sessions::tag_repos(&store, &scope, who.user(), dry_run).await?
        } else {
            let ids: std::collections::BTreeSet<String> =
                serde_json::from_value(req["ids"].clone())
                    .map_err(|_| Invalid("ids is a list of session ids".into()))?;
            crate::sessions::mark_automated(&store, &scope, who.user(), &ids, dry_run).await?
        };
        let total: usize = counts.values().sum();
        eprintln!(
            "{}: {} {} {total} in {scope}",
            req["op"].as_str().unwrap_or_default(),
            who.user(),
            if dry_run { "counted" } else { "changed" }
        );
        return Ok(
            json!({"org": org, "scope": scope.to_string(), "dry_run": dry_run,
                         "sessions": total, "by_user": counts}),
        );
    }
    if req["op"] == "hold_advice" || req["op"] == "ratify_advice" {
        // Team notes held back from everyone (`hold_advice`, `hold: true` the default) or served again
        // (`crate::advice::hold`), or ratified for everyone (`ratify_advice`, `ratify: true` the default) or no
        // longer (`crate::advice::ratify`): the org's admins (or the operator). It writes the advice map, as a learn does: the writer lease's holder,
        // while no learn runs in the scope.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        let ratifying = req["op"] == "ratify_advice";
        let verb = if ratifying { "ratify" } else { "hold" };
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not {verb} advice in org {org} (only its admins may)",
                who.user()
            ))
            .into());
        }
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        let keys: std::collections::BTreeSet<String> = serde_json::from_value(req["keys"].clone())
            .ok()
            .filter(|k: &std::collections::BTreeSet<String>| !k.is_empty())
            .ok_or_else(|| Invalid("keys is a list of note keys (category/situation)".into()))?;
        let acl: Vec<String> = match &req["acl"] {
            Value::Null => vec!["*".into()],
            v => serde_json::from_value(v.clone())
                .map_err(|_| Invalid("acl is a list of ACL entries, such as group:sales".into()))?,
        };
        let hold = req["hold"].as_bool() != Some(false);
        let ratify = req["ratify"].as_bool() != Some(false);
        if !cell::mine(&scope) {
            return Err(Refused(format!(
                "{org} is served by its own cell: select it (?org={org} or x-memstore-org) to {verb} its advice"
            ))
            .into());
        }
        // Not the server doing the background writing (a serving pod, whose cell's worker writes): checked here, so a
        // key with no note is refused now, and queued for the writer (`crate::advice_requests`).
        if !state.writer.holds() {
            crate::advice::check_hold(&store, &scope, &acl, &keys)
                .await
                .map_err(|e| match e.downcast_ref::<crate::extract::Refused>() {
                    Some(r) => Refused(r.to_string()).into(),
                    None => e,
                })?;
            let r = crate::advice_requests::Request {
                op: verb.into(),
                by: who.user().to_string(),
                at: crate::now_micros(),
                acl: acl.clone(),
                keys: keys.clone(),
                hold,
                ratify,
                min_wrong: 0,
                resort: false,
                rewrite: Default::default(),
                force: false,
                note: None,
            };
            let id = crate::advice_requests::queue(&store, &scope, &r).await?;
            let doing = match (ratifying, if ratifying { ratify } else { hold }) {
                (false, true) => "holding",
                (false, false) => "releasing",
                (true, true) => "ratifying",
                (true, false) => "withdrawing the ratification of",
            };
            eprintln!(
                "{}: {} queued {doing} {keys:?} in {scope} for the writer ({id})",
                req["op"].as_str().unwrap_or_default(),
                who.user(),
            );
            let mut v = json!({"org": org, "scope": scope.to_string(), "queued": id, "keys": keys,
                               "applies": QUEUED_FOR_WRITER});
            v[if ratifying { "ratify" } else { "hold" }] =
                json!(if ratifying { ratify } else { hold });
            return Ok(v);
        }
        let Some(_claim) = crate::advice_loop::claim(&scope) else {
            return Err(Refused(format!(
                "advice is being learned in {scope}: try again when it is done"
            ))
            .into());
        };
        let refused = |e: anyhow::Error| match e.downcast_ref::<crate::extract::Refused>() {
            Some(r) => Refused(r.to_string()).into(),
            None => e,
        };
        if ratifying {
            let ratified =
                crate::advice::ratify(&state.writing_store(), &scope, &acl, &keys, ratify)
                    .await
                    .map_err(refused)?;
            eprintln!(
                "ratify_advice: {} {} {keys:?} in {scope}",
                who.user(),
                if ratify {
                    "ratified"
                } else {
                    "withdrew the ratification of"
                }
            );
            return Ok(json!({"org": org, "scope": scope.to_string(), "ratified": ratified}));
        }
        let held = crate::advice::hold(&state.writing_store(), &scope, &acl, &keys, hold)
            .await
            .map_err(refused)?;
        eprintln!(
            "hold_advice: {} {} {keys:?} in {scope}",
            who.user(),
            if hold { "held" } else { "released" }
        );
        return Ok(json!({"org": org, "scope": scope.to_string(), "held": held}));
    }
    if req["op"] == "write_advice" {
        // A team note an org admin writes as it is, for one kind of task (`crate::advice::write_admin`): a team's
        // runbook, or a note learned elsewhere, served as written and pinned against learning; `note` left out takes
        // the note an admin wrote there out. The org's admins (or the operator); `dry_run: true` says what it would
        // do and writes nothing. It writes the advice map, as a learn does: the writer lease's holder, while no
        // learn runs in the scope.
        let org = req["org"].as_str().unwrap_or_default();
        crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
        let dir = Directory::load(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not write advice in org {org} (only its admins may)",
                who.user()
            ))
            .into());
        }
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        };
        let text = |f: &str| -> Result<String> {
            match &req[f] {
                Value::Null => Ok(String::new()),
                Value::String(s) => Ok(s.clone()),
                _ => Err(Invalid(format!("{f} is text")).into()),
            }
        };
        let note = crate::advice::AdminNote {
            category: text("category")?,
            about: text("about")?,
            situation: text("situation")?,
            when: text("when")?,
            note: match &req["note"] {
                Value::Null => None,
                Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
                _ => {
                    return Err(Invalid(
                        "note is the note's markdown; leave it out to take the note out".into(),
                    )
                    .into());
                }
            },
            label: text("label")?,
        };
        let acl: Option<Vec<String>> = match &req["acl"] {
            Value::Null => None,
            v => Some(serde_json::from_value(v.clone()).map_err(|_| {
                Invalid("acl is a list of ACL entries, such as group:sales".into())
            })?),
        };
        let dry_run = req["dry_run"] == true;
        if !cell::mine(&scope) {
            return Err(Refused(format!(
                "{org} is served by its own cell: select it (?org={org} or x-memstore-org) to write its advice"
            ))
            .into());
        }
        let refused = |e: anyhow::Error| match e.downcast_ref::<crate::extract::Refused>() {
            Some(r) => Refused(r.to_string()).into(),
            None => e,
        };
        // Not the server doing the background writing: checked here (a dry run), so a note that can't be written is
        // refused now, and queued for the writer (`crate::advice_requests`).
        if !state.writer.holds() {
            let would =
                crate::advice::write_admin(&store, &scope, who.user(), acl.as_deref(), &note, true)
                    .await
                    .map_err(refused)?;
            if dry_run {
                return Ok(
                    json!({"org": org, "scope": scope.to_string(), "dry_run": true,
                                 "advice": would}),
                );
            }
            let r = crate::advice_requests::Request {
                op: "write".into(),
                by: who.user().to_string(),
                at: crate::now_micros(),
                acl: acl.clone().unwrap_or_default(),
                keys: [would.key.clone()].into(),
                hold: false,
                ratify: false,
                min_wrong: 0,
                resort: false,
                rewrite: Default::default(),
                force: false,
                note: Some(note),
            };
            let id = crate::advice_requests::queue(&store, &scope, &r).await?;
            eprintln!(
                "write_advice: {} queued {} {} in {scope} for the writer ({id})",
                who.user(),
                would.action,
                would.key
            );
            return Ok(json!({"org": org, "scope": scope.to_string(), "queued": id,
                             "key": would.key, "action": would.action,
                             "applies": QUEUED_FOR_WRITER}));
        }
        let _claim = match dry_run {
            true => None,
            false => Some(crate::advice_loop::claim(&scope).ok_or_else(|| {
                Refused(format!(
                    "advice is being learned in {scope}: try again when it is done"
                ))
            })?),
        };
        let wrote = crate::advice::write_admin(
            &state.writing_store(),
            &scope,
            who.user(),
            acl.as_deref(),
            &note,
            dry_run,
        )
        .await
        .map_err(refused)?;
        if !dry_run {
            eprintln!(
                "write_advice: {} {} {} in {scope}{}",
                who.user(),
                wrote.action,
                wrote.key,
                match &note.note {
                    Some(_) => format!(" ({})", note.label.trim()),
                    None => String::new(),
                }
            );
        }
        return Ok(
            json!({"org": org, "scope": scope.to_string(), "dry_run": dry_run,
                         "advice": wrote}),
        );
    }
    if matches!(
        req["op"].as_str(),
        Some("create_dream" | "get_dream" | "list_dreams" | "run_dream" | "cancel_dream")
    ) {
        return dream_jobs::handle(state, who, via, superuser, &req)
            .await
            .map_err(|e| match crate::limits::LimitReached::of(&e) {
                Some(_) => e,
                None => Refused(format!("{e:#}")).into(),
            });
    }
    if req["op"] == "learn_advice" {
        // Learning reads every rewarded run in the scope, traces kept to their recorders included, so only the
        // org's admins (or the operator) start it. It runs on: the reply says it started.
        let org = req["org"].as_str().unwrap_or_default();
        let dir = Directory::load(&store).await?;
        if !superuser && !dir.is_admin(who.user(), via, org) {
            return Err(Refused(format!(
                "{} may not learn advice in org {org} (only its admins may)",
                who.user()
            ))
            .into());
        }
        // A team is isolated from the rest of its org, its admins included: only its own readers.
        let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
            Some(t) if superuser => Scope::team(org, t)?,
            Some(t) => dir
                .resolve(who.user(), via, Some(org), Some(t))
                .map_err(|e| Refused(format!("{e:#}")))?,
            None => Scope::org(org)?,
        };
        let acl: Vec<String> = match &req["acl"] {
            Value::Null => vec!["*".into()],
            v => serde_json::from_value(v.clone())
                .map_err(|_| Invalid("acl is a list of ACL entries, such as group:sales".into()))?,
        };
        let min_wrong = req["min_wrong"].as_u64().unwrap_or(2) as usize;
        // `resort`: from a new map, every run sorted and every note written again (`crate::advice::relearn`).
        let resort = req["resort"].as_bool() == Some(true);
        // `rewrite`: these notes (by key) written again whole now, whatever changed; `force`: every note whose
        // runs changed updated, served lately or not (`crate::advice::Pass`).
        let rewrite: std::collections::BTreeSet<String> = match &req["rewrite"] {
            Value::Null => Default::default(),
            v => serde_json::from_value(v.clone()).map_err(|_| {
                Invalid("rewrite is a list of note keys (category/situation)".into())
            })?,
        };
        let force = req["force"].as_bool() == Some(true);
        let Some(cx) = crate::extract::Extractor::advice_from_env()? else {
            return Err(Refused("this server has no model to learn advice with".into()).into());
        };
        // Learning writes advice, which only the writer lease's holder does: two servers learning at once would
        // each pay for it and commit it twice.
        // The org's cell's lease: selecting the org (`?org=`) sends this to that cell.
        if !cell::mine(&scope) {
            return Err(Refused(format!(
                "{org} is served by its own cell: select it (?org={org} or x-memstore-org) to learn its advice"
            ))
            .into());
        }
        // Not the server doing the background writing (a serving pod, whose cell's worker writes): queued for the
        // writer (`crate::advice_requests`).
        if !state.writer.holds() {
            let r = crate::advice_requests::Request {
                op: "learn".into(),
                by: who.user().to_string(),
                at: crate::now_micros(),
                acl,
                keys: Default::default(),
                hold: false,
                ratify: false,
                min_wrong,
                resort,
                rewrite,
                force,
                note: None,
            };
            let id = crate::advice_requests::queue(&store, &scope, &r).await?;
            eprintln!(
                "learn_advice: {} queued a learn in {scope} for the writer ({id})",
                who.user()
            );
            return Ok(
                json!({"org": org, "team": req["team"], "learning": "queued", "queued": id,
                             "applies": LEARN_QUEUED_FOR_WRITER,
                             "status": {"op": "advice_status", "org": org, "team": req["team"]}}),
            );
        }
        // One learn at a time in a scope: the server's own timer (`crate::advice_loop`) may be learning there.
        let Some(claim) = crate::advice_loop::claim(&scope) else {
            // A resort asked for while the timer learns isn't done: said, so it is asked again.
            return Ok(
                json!({"org": org, "team": req["team"], "learning": true, "already": true,
                             "resort": false}),
            );
        };
        let s = scope.clone();
        let store = state.writing_store();
        state.background("advice_learn", async move {
            let _claim = claim;
            let pass = crate::advice::Pass {
                resort,
                rewrite,
                force,
                ..Default::default()
            };
            let learn = crate::advice_loop::learn_all(&store, &s, &cx, &acl, min_wrong, pass, None);
            let done = crate::log_org::with(s.org_name(), learn).await;
            match done {
                Ok(done) => eprintln!("advice {s:?}: {}", json!(done)),
                Err(e) => eprintln!("advice {s:?}: failed: {e:#}"),
            }
        });
        return Ok(
            json!({"org": org, "team": req["team"], "learning": true, "resort": resort,
                   "rewrite": req["rewrite"], "force": force,
                   "status": {"op": "advice_status", "org": org, "team": req["team"]}}),
        );
    }
    if req["op"] == "purge_team" {
        // An org's admins (and the operator) delete a team and its memory (`crate::offboard::purge_team`).
        let actor = Actor {
            user: who.user().to_string(),
            superuser,
            via: via.clone(),
            owner: false,
            file_keys: Default::default(),
        };
        let org = req["org"]
            .as_str()
            .ok_or_else(|| Invalid("which org?".into()))?
            .to_string();
        let team = req["team"]
            .as_str()
            .ok_or_else(|| Invalid("which team?".into()))?
            .to_string();
        let confirm = req["confirm"].as_str().map(String::from);
        let state = state.clone();
        // Detached, as a clear is: a caller that stops waiting never stops it halfway.
        let purging = tokio::spawn(async move {
            let done =
                crate::offboard::purge_team(&store, &actor, &org, &team, confirm.as_deref()).await;
            let refused = done.as_ref().err().is_some_and(|e| {
                e.downcast_ref::<crate::people::directory::Invalid>()
                    .is_some()
                    || e.downcast_ref::<crate::people::directory::Refused>()
                        .is_some()
            });
            if !refused {
                // Nothing of the team is served from this server's caches, nor kept in the training log.
                let gone = Scope::team(&org, &team).ok();
                state
                    .served
                    .lock()
                    .unwrap()
                    .retain(|s| Some(s) != gone.as_ref());
                // A fresh store, as after any delete, but holding what this one held of every other scope: a store
                // made cold cost the org a full build of its visibility and a reload of its tables at each purge.
                match &gone {
                    Some(gone) => renew_store_without(&state, gone),
                    None => renew_store(&state),
                }
                // The calls that read the team's memory, by its markers: one prefix, not a sweep of the org's
                // whole log (minutes for a busy org, each marker checked against a store just made cold).
                if let Some(gone) = &gone {
                    match crate::extract::train_log::purge_scope(gone).await {
                        Ok(n) if n > 0 => eprintln!("training log: purged {n} calls of {gone}"),
                        Ok(_) => {}
                        Err(e) => eprintln!("training log: purging {gone}'s calls failed: {e:#}"),
                    }
                }
            }
            match &done {
                Ok(v) => eprintln!("purge_team {org}/{team}: done: {v}"),
                Err(e) => eprintln!("purge_team {org}/{team}: failed: {e:#}"),
            }
            done
        });
        return purging.await.context("the purge stopped")?;
    }
    if req["op"] == "clear_org" {
        // The operator empties an org's memory and keeps the org (`crate::offboard::clear_org`).
        let actor = Actor {
            user: who.user().to_string(),
            superuser,
            via: via.clone(),
            owner: false,
            file_keys: Default::default(),
        };
        let org = req["org"]
            .as_str()
            .ok_or_else(|| Invalid("which org?".into()))?;
        let org = org.to_string();
        let confirm = req["confirm"].as_str().map(String::from);
        let state = state.clone();
        // A clear takes minutes on a busy catalog: it runs on its own, so a caller that stops waiting (a client's
        // timeout, a closed connection) never stops it halfway. The caller hears how it ended when it waits that long.
        let clearing = tokio::spawn(async move {
            // Sessions held here are written first, so none is left to write into the empty memory after (one
            // written later anyway is older than the clear, and dropped: `sessions::still_theirs`).
            if superuser {
                crate::sessions::flush().await.context(
                    "sessions held here couldn't be written before the clear: nothing cleared",
                )?;
            }
            let done = crate::offboard::clear_org(&store, &actor, &org, confirm.as_deref()).await;
            // Nothing of what was there is served from this server's caches, nor kept in the training log: also
            // after a clear that stopped partway (run again, it finishes). Not after a refusal, which changed nothing.
            let refused = done.as_ref().err().is_some_and(|e| {
                e.downcast_ref::<crate::people::directory::Invalid>()
                    .is_some()
                    || e.downcast_ref::<crate::people::directory::Refused>()
                        .is_some()
            });
            if superuser && !refused {
                after_org_delete(&state, &org).await;
            }
            match &done {
                Ok(v) => eprintln!("clear_org {org}: done: {v}"),
                Err(e) => eprintln!("clear_org {org}: failed: {e:#}"),
            }
            done
        });
        return clearing.await.context("the clear stopped")?;
    }
    if req["op"] == "retract_facts" {
        return fact_retract::handle(state, &store, via, &req).await;
    }
    if req["op"] == "forget_source" {
        // An import undone: an org's admins in their own org, the operator anywhere (`crate::offboard::forget_sources`).
        let actor = Actor {
            user: who.user().to_string(),
            superuser,
            via: via.clone(),
            owner: false,
            file_keys: Default::default(),
        };
        let org = req["org"]
            .as_str()
            .ok_or_else(|| Invalid("which org?".into()))?;
        let (targets, named) = forget_source_targets(&req)?;
        let dry_run = req["dry_run"] == true;
        let done = crate::offboard::forget_sources(
            &store,
            &actor,
            org,
            req["team"].as_str(),
            &targets,
            &named,
            dry_run,
        )
        .await?;
        if !dry_run {
            // This server's own caches of what was rewritten go with a fresh store, and the training log with it.
            renew_store(state);
            sweep_train_log(&store, Some(org)).await;
        }
        return Ok(done);
    }
    if req["op"] == "forget_user"
        || req["op"] == "export_org"
        || req["op"] == "purge_retracted"
        || req["op"] == "retention"
    {
        // Offboarding: an org's admins in their own org, the operator anywhere (`crate::offboard`).
        let actor = Actor {
            user: who.user().to_string(),
            superuser,
            via: via.clone(),
            owner: false,
            file_keys: Default::default(),
        };
        let org = req["org"].as_str();
        if req["op"] == "export_org" {
            let org = org.ok_or_else(|| Invalid("which org?".into()))?;
            let files = crate::offboard::export_org(&store, &actor, Some(who), org).await?;
            let files: serde_json::Map<String, Value> = files
                .into_iter()
                .map(|(p, rows)| (p, json!(rows)))
                .collect();
            return Ok(json!({"org": org, "files": files}));
        }
        if req["op"] == "retention" {
            let org = org.ok_or_else(|| Invalid("which org?".into()))?;
            let rules: Option<Vec<String>> = match &req["rules"] {
                Value::Null => None,
                v => Some(
                    serde_json::from_value(v.clone())
                        .map_err(|_| Invalid("rules are a list of <source prefix>=<age>".into()))?,
                ),
            };
            let done = crate::offboard::retention(
                &store,
                &actor,
                org,
                req["team"].as_str(),
                rules.as_deref(),
            )
            .await?;
            sweep_train_log(&store, Some(org)).await;
            return Ok(done);
        }
        if req["op"] != "purge_retracted" {
            let user = req["user"].as_str().unwrap_or_default();
            return forget_user_for_good(state, &actor, user, org).await;
        }
        let org = org.ok_or_else(|| Invalid("which org?".into()))?;
        let done = crate::offboard::purge_retracted(&store, &actor, org).await?;
        // This server's own caches of what was rewritten go with a fresh store.
        renew_store(state);
        sweep_train_log(&store, Some(org)).await;
        return Ok(done);
    }
    let deleting = match req["op"].as_str() {
        Some("delete_org") => req["org"].as_str().map(String::from),
        _ => None,
    };
    if deleting.is_some() && req["dry_run"] != true {
        before_org_delete(state, &store).await;
    }
    let mut change: Change = match serde_json::from_value(req.clone()) {
        Ok(change) => change,
        // The operator and the named org's admins hear what is wrong with it; anyone else is refused, as
        // they would be for the change made right.
        Err(e) => {
            let why = format!("not a directory change: {e}");
            let org = req["org"].as_str().unwrap_or_default();
            if superuser
                || Directory::load(&store)
                    .await?
                    .is_admin(who.user(), via, org)
            {
                return Err(Invalid(why).into());
            }
            return Err(Refused(why).into());
        }
    };
    // `apikey import`: the rows are this server's own keys file's, by the ids asked for, never what the request
    // says they are: a keys file's hashes can be read without holding its keys, so a row naming a hash is no
    // proof of holding the key, and an import of one could capture that key's requests.
    if let Change::ImportKeys { keys, .. } = &mut change {
        let held = state
            .token_auth()
            .map(|a| a.file_key_callers())
            .unwrap_or_default();
        for k in keys.iter_mut() {
            let Some(h) = held.iter().find(|h| h.id == k.id) else {
                let msg = format!(
                    "this server's keys file holds no key {}: import it through a server that has it (or with --direct, as the catalog's owner)",
                    k.id
                );
                return Err(Refused(msg).into());
            };
            *k = crate::people::directory::FileKey {
                id: h.id.clone(),
                sha256: h.sha256.clone(),
                user: h.user.clone(),
                groups: h.groups.clone(),
                admin: h.admin,
                provisioner: h.provisioner,
                platform: h.platform.clone(),
            };
        }
    }
    // A provider's client secret is sealed here, before anything is planned or stored: the directory
    // never holds it in plain text.
    crate::people::directory::seal_secrets(&mut change, state.secret_key.as_ref())?;
    if let Change::SetProvider { provider, .. } = &change
        && let Some(auth::secret::Stored::Env(n)) =
            provider.client_secret.as_deref().map(auth::secret::stored)
        && state.secret_var(n).is_none_or(|v| v.is_empty())
    {
        let msg = format!("the client secret is env:{n}, but {n} is not set on this server");
        return Err(Refused(msg).into());
    }
    // One key, one caller: a new key may not be one of this server's file keys (`plan`, `CreateKey`).
    let actor = Actor {
        user: who.user().to_string(),
        superuser,
        via: via.clone(),
        owner: false,
        file_keys: state
            .token_auth()
            .map(|a| a.file_key_hashes())
            .unwrap_or_default(),
    };
    let dry_run = req["dry_run"] == true;
    // The operators' Organization makes operators; bound to an org, it would also sign them in there.
    let operators = state
        .token_auth()
        .and_then(|a| a.auth0())
        .and_then(|a| a.operators());
    if let Change::CreateOrg {
        auth0_org: Some(id),
        ..
    }
    | Change::SetAuth0Org {
        auth0_org: Some(id),
        ..
    } = &change
        && operators == Some(id.as_str())
    {
        let msg = format!("{id} is the operators' Auth0 organization: it binds to no org");
        return Err(Refused(msg).into());
    }
    if let (Change::SetProvider { provider, .. }, Some(auth)) = (&change, state.token_auth()) {
        // Checked before it's stored: a provider the server can't read would lock the org out.
        plan(&Directory::load(&store).await?, &actor, &change)?;
        let issuer = provider.issuer.trim_end_matches('/');
        if let Some(o) = auth.oidc()
            && o.issuer == issuer
            && let Some(c) = provider.client_ids.iter().find(|c| o.audiences.contains(c))
        {
            let msg =
                format!("client {c} is the server's own sign-in: register a client for the org");
            return Err(Refused(msg).into());
        }
        // The Auth0 tenant signs people in to the org its Organization is bound to (set_auth0_org), not
        // as an org's own provider, which could sign in anyone the tenant knows.
        if auth.auth0().is_some_and(|a| a.issuer() == issuer) {
            let msg = format!(
                "{issuer} is the platform's Auth0 tenant: the operator binds the org to its Auth0 organization instead"
            );
            return Err(Refused(msg).into());
        }
        if let Err(e) = auth.check_issuer(issuer).await {
            return Err(
                Refused(format!("can't use {issuer} as an identity provider: {e:#}")).into(),
            );
        }
    }
    let events = if dry_run {
        plan(&Directory::load(&store).await?, &actor, &change)?
    } else {
        apply(&store, &actor, &change).await?
    };
    if !dry_run {
        *state.providers.lock().unwrap() = None;
        // A new request: the org's admins are told, after this reply (mail is slow, and may be off).
        if let Change::RequestJoin { org } = &change
            && !events.is_empty()
        {
            let (st, org, user) = (Arc::clone(state), org.clone(), who.user().to_string());
            state.background("notify", join::notify(st, org, user));
        }
        // An unverified sign-in let in: the person is told they can sign in now.
        if let Change::ApproveSignIn { org, user, .. } = &change
            && !events.is_empty()
        {
            let (st, org, user) = (Arc::clone(state), org.clone(), user.clone());
            state.background("notify", signin::approved(st, org, user));
        }
        if matches!(
            change,
            Change::SetSettings { .. } | Change::DeleteOrg { .. }
        ) && crate::extract::train_log::enabled()
        {
            follow_train_log(&store).await;
        }
        // Someone removed from the org (or a team) holds nothing here from their next request: membership
        // is read from the directory on every request anyway; this also drops what a gateway told this
        // server about them (their cached principal), so it is asked again.
        let gone: Vec<String> = match &change {
            Change::RemoveMember { user, .. } => vec![user.clone()],
            Change::RemoveFromTeam { users, .. } => users.clone(),
            _ => vec![],
        };
        if !gone.is_empty() {
            let gone: std::collections::BTreeSet<String> = gone
                .iter()
                .map(|u| crate::people::directory::user_id(u))
                .collect();
            state
                .callers
                .lock()
                .unwrap()
                .retain(|_, (_, p)| !gone.contains(&crate::people::directory::user_id(p.user())));
        }
    }
    if let (Some(org), false) = (&deleting, dry_run) {
        after_org_delete(state, org).await;
    }
    let changes: Vec<String> = events.iter().map(|e| e.describe()).collect();
    Ok(json!({"changes": changes, "dry_run": dry_run}))
}

/// What a delete of an org does on this server before the directory change: its buffered audit rows land, so the
/// purge removes them with the rest of the org's rows instead of their outliving it.
async fn before_org_delete(state: &State, store: &Store) {
    if let Err(e) = state.audit.flush(store).await {
        eprintln!("audit: events not written before an org delete: {e:#}");
    }
}

/// What a delete of `org` does on this server after the directory change: nothing of the org is served, indexed or
/// counted here any more, and the training log holds none of its calls.
async fn after_org_delete(state: &State, org: &str) {
    state
        .served
        .lock()
        .unwrap()
        .retain(|s| s.org_name() != Some(org));
    state.key_uses.lock().unwrap().retain(|_, u| u.org != org);
    renew_store(state);
    if let Err(e) = crate::extract::train_log::purge_org(org).await {
        eprintln!("training log: not purged of org {org}: {e:#}");
    }
}

/// Deletes `org` for good as `actor` may (`delete_org` with its name confirmed): the directory change and the
/// purge, with this server's part before and after them. A platform's `DELETE /tenants/{id}` is this. The caches
/// go even when the purge stops partway: nothing of a deleted org is served, whatever is left to purge.
async fn delete_org_for_good(
    state: &State,
    actor: &crate::people::directory::Actor,
    org: &str,
) -> Result<Vec<crate::people::directory::Event>> {
    let store = state.store.read().unwrap().clone();
    before_org_delete(state, &store).await;
    let change = crate::people::directory::Change::DeleteOrg {
        org: org.to_string(),
        confirm: Some(org.to_string()),
    };
    let done = crate::people::directory::apply(&store, actor, &change).await;
    after_org_delete(state, org).await;
    done
}

/// Forgets `user` in `org` (every org with `None`, the operator's) as `actor` may ([`crate::offboard::forget_user`]),
/// then drops this server's caches of what was rewritten and sweeps the training log of it: the operator's and
/// an org admin's `forget_user`, and a platform's `POST /tenants/{id}/users/{user}/forget`.
async fn forget_user_for_good(
    state: &State,
    actor: &crate::people::directory::Actor,
    user: &str,
    org: Option<&str>,
) -> Result<Value> {
    let store = state.store.read().unwrap().clone();
    let done = crate::offboard::forget_user(&store, actor, user, org).await?;
    renew_store(state);
    sweep_train_log(&store, org).await;
    Ok(done)
}

/// Removes from the training log, if there is one, what the memory has just lost: the calls that read an episode or a
/// run that is gone from `org` (every org with `None`). A failure is logged: the timer sweeps again.
async fn sweep_train_log(store: &Store, org: Option<&str>) {
    if !crate::extract::train_log::enabled() {
        return;
    }
    match crate::train_data::sweep(store, org).await {
        Ok(done) if done.purged > 0 => eprintln!("training log: purged {} calls", done.purged),
        Ok(_) => {}
        Err(e) => eprintln!("training log: sweep failed: {e:#}"),
    }
}

/// Has the training log keep the calls of the orgs whose settings say so (`Settings::train_log`), as the directory
/// stands now. A directory that can't be read leaves what was followed: before the first read, nobody's.
async fn follow_train_log(store: &Store) {
    match crate::people::directory::Directory::load(store).await {
        Ok(dir) => crate::extract::train_log::follow(dir),
        Err(e) => {
            eprintln!(
                "training log: can't read the directory ({e:#}); logging what it said before"
            );
            crate::extract::train_log::follow_none();
        }
    }
}

/// [`renew_store`] after only `scope`'s memory was deleted: the fresh store holds what this server held of every
/// other scope ([`Store::renewed_without`]).
fn renew_store_without(state: &State, scope: &Scope) {
    // Copied and swapped under one guard: a store another delete swapped in meanwhile is never replaced by a copy
    // of what was held before it.
    let mut store = state.store.write().unwrap();
    *store = Arc::new(store.renewed_without(scope));
}

/// Replace the server's store with a fresh one on the same catalog (sharing the directory): after memory
/// was deleted, nothing this server cached of it is served again.
fn renew_store(state: &State) {
    let fresh = {
        let current = state.store.read().unwrap().clone();
        // On the same index location and chunking: a local server's (`serve --local`) is its directory's, which a
        // store made anew wouldn't know, and its next update would build the index again somewhere else.
        Arc::new(
            Store::new(current.catalog())
                .sharing_directory(&current)
                .with_index_base(current.index_base())
                .with_chunking(current.chunking().0, current.chunking().1),
        )
    };
    *state.store.write().unwrap() = fresh;
}

/// Each admin's activity page (`/admin {op: "activity"}`), by memory state and answer log: Home's week and the
/// Advice page's serving, whose numbers lag what was added since by an hour at most.
static ACTIVITY: std::sync::LazyLock<crate::kept_answers::Kept<Value>> =
    std::sync::LazyLock::new(|| crate::kept_answers::Kept::summary(200).leaves_out_uncounted());

/// [`ACTIVITY`] as Studio's Traces and Not answered list it (`light: true`, a page at a time): answered from its kept
/// answer however old while memory lost nothing since, the next worked out in the background
/// ([`crate::kept_answers::Kept::however_old`]), as the sidebar's other reads are.
static ACTIVITY_LISTED: std::sync::LazyLock<crate::kept_answers::Kept<Value>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(200)
            .however_old()
            .leaves_out_uncounted()
    });

/// `/admin {op: "activity"}` in `scope` for `who`, already let read it: every person's sessions and asks in the
/// window, kept by memory state and the scope's answer log ([`crate::kept_answers`]), as it reads the whole log. Kept
/// by the reader (who, and every group they read as) and what they asked for (the person, the window, the page): the
/// window ends when the answer was worked out ([`crate::kept_answers::At::windowed`]), never more than
/// [`crate::kept_answers::SUMMARY_STALE`] before now; for a list's read (`light`), however long before, while memory
/// lost nothing since ([`ACTIVITY_LISTED`]).
async fn activity_kept(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    req: &Value,
) -> Result<Value> {
    let since_secs = req["since_secs"].as_i64().unwrap_or(30 * 86_400);
    audit_window(&json!({"since_secs": since_secs}))?;
    let limit = req["limit"].as_u64().unwrap_or(100).clamp(1, 500) as usize;
    let user = req["user"].as_str().map(String::from);
    let after = match &req["after"] {
        Value::Null => None,
        Value::String(a) => {
            Some(crate::activity::cursor_of(a).ok_or_else(|| {
                crate::people::directory::Invalid("after is a page's next".into())
            })?)
        }
        _ => return Err(crate::people::directory::Invalid("after is a page's next".into()).into()),
    };
    let how = crate::activity::Listing {
        light: req["light"] == true,
        gaps_only: req["gaps_only"] == true,
        after,
    };
    let mark = crate::kept_answers::Mark::read(store, scope).await?;
    let now = store.lagging_visibility(scope, crate::MAIN).await?;
    let log = crate::kept_answers::Log::read(store, scope).await?;
    let at = crate::kept_answers::At::with_log(mark, &now, log).windowed();
    crate::phases::mark("activity pinned");
    let key = format!(
        "{}\n{}\n{since_secs}\n{limit}\n{}",
        crate::kept_answers::reader_key(who),
        user.as_deref()
            .map_or_else(String::new, |u| format!("user {u}")),
        how.key(),
    );
    let (store2, scope2) = (store.clone(), scope.clone());
    let kept: &'static crate::kept_answers::Kept<Value> = match how.light {
        true => &ACTIVITY_LISTED,
        false => &ACTIVITY,
    };
    let v = kept
        .get(&scope.namespace(), &key, at, true, || async move {
            let (since, _) = audit_window(&json!({"since_secs": since_secs}))?;
            // Only the entries the page counts are copied out of the log (a GB in a large org): those of the window,
            // and those of the month its chart counts by day ([`crate::activity::view`] reads no other).
            let from = since.min(crate::activity::by_day_from());
            let log = crate::qa_log::list_where(&store2, &scope2, None, |l| {
                l.updated_at.max(l.asked_at) >= from
            })
            .await?;
            Ok(crate::activity::view(
                &log,
                user.as_deref(),
                since,
                limit,
                &how,
            ))
        })
        .await?;
    crate::phases::mark("activity read");
    Ok((*v).clone())
}

/// An audit read's window: since when (µs since the epoch; `since_secs` ago, a day by default) and
/// which kind of event.
fn audit_window(req: &Value) -> Result<(i64, Option<audit::Kind>)> {
    use crate::people::directory::Invalid;
    let since_secs = match &req["since_secs"] {
        Value::Null => 86_400,
        v => v
            .as_i64()
            .filter(|s| *s >= 0)
            .ok_or_else(|| Invalid("since_secs is a number of seconds".into()))?,
    };
    let kind = match req["kind"].as_str() {
        None => None,
        Some(k) => Some(audit::Kind::parse(k).map_err(|e| Invalid(e.to_string()))?),
    };
    let since = chrono::Utc::now().timestamp_micros() - since_secs.saturating_mul(1_000_000);
    Ok((since, kind))
}

/// `/metrics` in the Prometheus text format.
fn metrics_reply(state: &State) -> Response<Full<Bytes>> {
    let ok = *state.index_ok.lock().unwrap();
    let since = ok.unwrap_or(state.started);
    state.metrics.index_lag.set(since.elapsed().as_secs_f64());
    state.metrics.scraped_memory();
    Response::builder()
        .header("content-type", "text/plain; version=0.0.4")
        .body(Full::new(Bytes::from(state.metrics.render())))
        .unwrap()
}

/// How often the inventory is counted (`AMPUP_MEMORY_TELEMETRY_INVENTORY_SECS`, at least 60, default 3600), and
/// another cell's orgs' storage measured ([`reports::measure_cell`]).
fn inventory_every() -> Result<Duration> {
    Ok(
        match std::env::var("AMPUP_MEMORY_TELEMETRY_INVENTORY_SECS") {
            Ok(v) => Duration::from_secs(
                v.parse::<u64>()
                    .context("AMPUP_MEMORY_TELEMETRY_INVENTORY_SECS")?
                    .max(60),
            ),
            Err(_) => Duration::from_secs(3600),
        },
    )
}

/// Send this server's state to its control plane: every `every`, and as soon as its conditions change;
/// its inventory every `inventory_every`, the first a few seconds after start; and the alerts its rules
/// raise or clear (`crate::alerts`), evaluated every `alerts_every`, as soon as they do. It runs apart from
/// serving, which an unreachable control plane never touches: payloads wait in the spool, and sending
/// backs off to once a minute until it answers again. An inventory is counted in a task of its own, so
/// a slow count never holds up a heartbeat.
///
/// Usage (`crate::usage`) goes every `every` too, the deployment's: this process's book added to every
/// other process's report (`reports`) and the book an older engine kept in the catalog
/// (`memory_system.usage_hours`), each hour (or, for a hosted deployment, each hour and org: `crate::usage::rows`)
/// sent when it changed since the control plane last took it, straight rather than through the spool (an hour's
/// latest counters are all that matter). None is sent before the control plane first answers this process, which
/// says how. The alerts read every process's readings the same way. Each answer may carry the control plane's
/// limits, the deployment's and each org's, which hold from then on (each org's written beside the reports, for
/// every process: `reports::keep_org_limits`).
async fn export_telemetry(
    state: Arc<State>,
    outbox: crate::telemetry::Outbox,
    every: Duration,
    inventory_every: Duration,
    alerts_every: Duration,
) {
    use crate::telemetry::Payload;
    let tick = Duration::from_secs(5).min(every);
    let mut evaluator = crate::alerts::Evaluator::new();
    let firing = crate::alerts::firing_gauge();
    evaluator.export(&firing);
    state.metrics.register(Box::new(firing.clone()));
    let dirs = crate::alerts::written_dirs(Some(outbox.mirror()));
    let mut alerts_at = std::time::Instant::now() + alerts_every;
    // Keys used lately that expire soon, for `key_expiry`: read from the directory and the key-usage table
    // every 10th evaluation (10 minutes by default), not every one: expiry is days away, and a refused
    // expired key is counted apart.
    let mut keys_expiring = 0;
    let mut keys_at = std::time::Instant::now();
    let mut last: Option<(std::time::Instant, Vec<crate::telemetry::Condition>)> = None;
    let mut retry_at = std::time::Instant::now();
    let mut failing = false;
    let mut inventory_at = std::time::Instant::now() + tick;
    type Counted = (crate::telemetry::Envelope, crate::telemetry::Envelope);
    let mut counting: Option<tokio::task::JoinHandle<Result<Counted>>> = None;
    let mut combined = crate::alerts::Combined::default();
    // The hours an older engine kept in the catalog and the control plane didn't take, read again every
    // 10 minutes (an older engine may still be stopping); and what the control plane took, from the reports'
    // place. Usage is sent once both are read.
    let mut kept: Option<Vec<(chrono::DateTime<chrono::Utc>, crate::usage::Bucket)>> = None;
    let mut kept_at = std::time::Instant::now();
    let mut delivered = None;
    let mut usage_at = std::time::Instant::now();
    // The orgs' stops last answered, until kept beside the reports.
    let mut org_limits: Option<std::collections::BTreeMap<String, crate::limits::PlanStop>> = None;
    loop {
        if std::time::Instant::now() >= kept_at {
            let store = state.store.read().unwrap().clone();
            match store.usage_hours().await {
                Ok(rows) => {
                    kept = Some(rows.into_iter().filter(|(_, b)| !b.acked).collect());
                    kept_at = std::time::Instant::now() + Duration::from_secs(600);
                }
                Err(err) => {
                    eprintln!("usage: the kept book doesn't read (retrying): {err:#}");
                    kept_at = std::time::Instant::now() + Duration::from_secs(60);
                }
            }
        }
        if delivered.is_none() {
            match reports::delivered(&state).await {
                Ok(d) => delivered = Some(d),
                Err(err) => {
                    eprintln!(
                        "usage: what the control plane took doesn't read (retrying): {}",
                        writer::redacted(&err)
                    );
                    reports::forget().await;
                }
            }
        }
        if let Some(p) = outbox.per_org() {
            state.per_org.store(p, std::sync::atomic::Ordering::Relaxed);
        }
        if counting.is_none() && std::time::Instant::now() >= inventory_at {
            inventory_at += inventory_every;
            let state = state.clone();
            counting = Some(tokio::spawn(async move {
                let inventory = telemetry_inventory(&state).await?;
                // How advice worked out, counted with the inventory.
                let advice = telemetry_advice(&state).await?;
                Ok((inventory, advice))
            }));
        }
        if counting.as_ref().is_some_and(|c| c.is_finished()) {
            match counting.take().unwrap().await {
                Ok(Ok((e, advice))) => {
                    for e in [&e, &advice] {
                        if let Err(err) = outbox.record(e) {
                            eprintln!("telemetry: not recorded: {err:#}");
                        }
                    }
                    *state.inventory.lock().unwrap() = Some(e);
                }
                Ok(Err(err)) => eprintln!("telemetry: no inventory: {err:#}"),
                Err(err) => eprintln!("telemetry: no inventory: {err}"),
            }
        }
        match telemetry_state(&state) {
            Ok(e) => {
                let Payload::State(s) = &e.payload else {
                    unreachable!("telemetry_state makes a state payload")
                };
                let due = last
                    .as_ref()
                    .is_none_or(|(at, c)| at.elapsed() >= every || *c != s.conditions);
                if due {
                    let changed = last.as_ref().is_some_and(|(_, c)| *c != s.conditions);
                    last = Some((std::time::Instant::now(), s.conditions.clone()));
                    if let Err(err) = outbox.record(&e) {
                        eprintln!("telemetry: not recorded: {err:#}");
                    }
                    // A change of health is sent now, not at the next retry.
                    if changed {
                        retry_at = std::time::Instant::now();
                    }
                }
            }
            Err(err) => eprintln!("telemetry: no state: {err:#}"),
        }
        if std::time::Instant::now() >= alerts_at {
            alerts_at = std::time::Instant::now() + alerts_every;
            if std::time::Instant::now() >= keys_at {
                keys_at = std::time::Instant::now() + alerts_every * 10;
                match keys_expiring_now(&state).await {
                    Ok(n) => keys_expiring = n,
                    Err(err) => {
                        eprintln!("alerts: keys' expiry unread (kept {keys_expiring}): {err:#}")
                    }
                }
            }
            let mut mine = alert_readings(&state, &dirs);
            mine.keys_expiring = keys_expiring;
            let others = others_reports(&state).await;
            let now = chrono::Utc::now();
            let readings = combined.step(
                std::iter::once((reports::holder(), &mine)).chain(
                    others
                        .iter()
                        .filter(|r| r.fresh(now))
                        .map(|r| (r.holder.as_str(), &r.readings)),
                ),
            );
            let events = evaluator.step(chrono::Utc::now(), &readings);
            evaluator.export(&firing);
            for e in &events {
                eprintln!(
                    "alert {} {} ({}, {} evaluations)",
                    e.name.as_str(),
                    if e.state == crate::telemetry::AlertState::Firing {
                        "firing"
                    } else {
                        "resolved"
                    },
                    e.severity.as_str(),
                    e.count
                );
            }
            for chunk in events.chunks(crate::telemetry::Alerts::MAX) {
                match crate::telemetry::DeploymentId::from_env() {
                    Ok(deployment) => {
                        let e = crate::telemetry::Envelope {
                            contract: crate::telemetry::CONTRACT,
                            deployment,
                            sent_at: chrono::Utc::now(),
                            payload: Payload::Alerts(crate::telemetry::Alerts {
                                events: chunk.to_vec(),
                            }),
                        };
                        if let Err(err) = outbox.record(&e) {
                            eprintln!("telemetry: not recorded: {err:#}");
                        }
                    }
                    Err(err) => eprintln!("telemetry: no alerts: {err:#}"),
                }
            }
            // An alert's change is sent now, not at the next retry.
            if !events.is_empty() {
                retry_at = std::time::Instant::now();
            }
        }
        if let (Some(kept), Some(took), Some(per_org)) = (&kept, &mut delivered, outbox.per_org())
            && std::time::Instant::now() >= usage_at
            && std::time::Instant::now() >= retry_at
        {
            usage_at = std::time::Instant::now() + every;
            let built = chrono::Utc::now();
            let mine = crate::usage::METER.book(built);
            let others = others_reports(&state).await;
            let by_org = std::iter::once(mine.as_slice())
                .chain(others.iter().filter_map(|r| r.usage_by_org.as_deref()));
            // Books without orgs: the catalog's, and an older process's report.
            let legacy = std::iter::once(kept.as_slice()).chain(
                others
                    .iter()
                    .filter(|r| r.usage_by_org.is_none())
                    .map(|r| r.usage.as_slice()),
            );
            let merged = crate::usage::merge(by_org, legacy, built);
            // Its own cell's as measured here, and each other cell's orgs' from that cell's newest measure.
            let gauges = crate::usage::with_cells(
                crate::usage::METER.last_gauges(),
                cell::me(),
                others
                    .iter()
                    .filter_map(|r| Some((r.cell.as_str(), r.stored.as_ref()?))),
                cell::of_org,
                built,
            );
            let hours = crate::usage::rows(&merged, per_org, took, gauges.as_ref(), built);
            let sent = match crate::telemetry::DeploymentId::from_env() {
                Ok(deployment) => {
                    let batch: Vec<crate::telemetry::Envelope> = hours
                        .iter()
                        .map(|u| crate::telemetry::Envelope {
                            contract: crate::telemetry::CONTRACT,
                            deployment: deployment.clone(),
                            sent_at: built,
                            payload: Payload::Usage(u.clone()),
                        })
                        .collect();
                    outbox.deliver(&batch).await
                }
                Err(err) => Err(err),
            };
            match sent {
                Ok(_) => {
                    if !hours.is_empty() {
                        let oldest = crate::usage::hour_of(built)
                            - chrono::TimeDelta::days(crate::usage::KEEP_DAYS);
                        took.extend(hours.into_iter().map(|u| ((u.hour, u.org.clone()), u)));
                        took.retain(|(h, _), u| *h >= oldest && crate::usage::keep_taken(u, built));
                        // Kept for a restart: lost, every hour is sent once more (each send replaces).
                        if let Err(err) = reports::keep_delivered(&state, took).await {
                            eprintln!(
                                "usage: what the control plane took not kept: {}",
                                writer::redacted(&err)
                            );
                            reports::forget().await;
                        }
                    }
                    if failing {
                        eprintln!("telemetry: the control plane answers again; usage sent");
                    }
                    failing = false;
                }
                Err(err) => {
                    if !failing {
                        eprintln!(
                            "telemetry: usage not sent ({err:#}); kept, retrying each minute"
                        );
                    }
                    failing = true;
                    retry_at = std::time::Instant::now() + Duration::from_secs(60);
                }
            }
        }
        if std::time::Instant::now() >= retry_at && outbox.pending().unwrap_or(0) > 0 {
            match outbox.flush().await {
                Ok(_) => {
                    if failing {
                        eprintln!("telemetry: the control plane answers again; spool sent");
                    }
                    failing = false;
                }
                Err(err) => {
                    if !failing {
                        eprintln!(
                            "telemetry: can't reach the control plane ({err:#}); keeping payloads, retrying each minute"
                        );
                    }
                    failing = true;
                    retry_at = std::time::Instant::now() + Duration::from_secs(60);
                }
            }
        }
        if let Some(l) = outbox.take_limits() {
            let mut held = state.limits.write().unwrap();
            if *held != l {
                eprintln!("telemetry: the control plane's limits are now {l:?}");
                *held = l;
            }
        }
        // Each org's: held here at once, and kept beside the reports for every other process (the cells serving
        // those orgs), until kept.
        if let Some(stops) = outbox.take_org_limits() {
            crate::limits::set_plan_stops(stops.clone());
            org_limits = Some(stops);
        }
        if let Some(stops) = &org_limits {
            match reports::keep_org_limits(&state, stops).await {
                Ok(()) => org_limits = None,
                Err(err) => {
                    eprintln!(
                        "telemetry: the orgs' stops not kept for the other processes (retrying): {}",
                        writer::redacted(&err)
                    );
                    reports::forget().await;
                }
            }
        }
        tokio::time::sleep(tick).await;
    }
}

/// `AMPUP_MEMORY_BYOK`: `on` when `ask_memory`'s model runs on the customer's own key (its asks cost less),
/// `off` (the default) otherwise.
fn byok_from_env() -> Result<bool> {
    match std::env::var("AMPUP_MEMORY_BYOK").as_deref() {
        Err(_) | Ok("off") | Ok("") => Ok(false),
        Ok("on") => Ok(true),
        Ok(v) => anyhow::bail!("AMPUP_MEMORY_BYOK is on or off, not {v}"),
    }
}

/// The answer to a request that the control plane's limits stop (`what`: `ingest` or `ask`): 402, with
/// the control plane's reason. `None` when it isn't stopped.
fn stopped(state: &State, what: &str) -> Option<Response<Full<Bytes>>> {
    let why = stopped_why(state, what)?;
    let body =
        json!({"error": why, "stopped": what, "reason": state.limits.read().unwrap().reason});
    Some(
        Response::builder()
            .status(StatusCode::PAYMENT_REQUIRED)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap(),
    )
}

/// Why `what` (`ingest` or `ask`) is stopped, if it is.
fn stopped_why(state: &State, what: &str) -> Option<String> {
    use crate::telemetry::Gate;
    let l = state.limits.read().unwrap();
    let gate = match what {
        "ingest" => l.ingest,
        _ => l.ask,
    };
    (gate == Gate::Stopped).then(|| {
        l.refusal(match what {
            "ingest" => "Ingestion",
            _ => "Asking",
        })
    })
}

/// Every other process's report (`reports`); none, and said, when they don't read now.
async fn others_reports(state: &State) -> Vec<Arc<reports::Report>> {
    match reports::others(state).await {
        Ok(r) => r,
        Err(err) => {
            eprintln!(
                "reports: other processes' counts unread, left out this time: {}",
                writer::redacted(&err)
            );
            reports::forget().await;
            vec![]
        }
    }
}

/// What the alert rules read (`crate::alerts`): this server's request metrics, the disks under `dirs`,
/// the directory, the extraction round and store commits.
fn alert_readings(state: &State, dirs: &[std::path::PathBuf]) -> crate::alerts::Readings {
    let mut r = crate::alerts::Readings {
        disk_used: crate::alerts::disk_used(dirs),
        directory_blocked: state
            .store
            .read()
            .unwrap()
            .directory_metrics()
            .blocked
            .get()
            != 0,
        extraction_backlog: crate::metrics::EXTRACTION_BACKLOG.get().max(0) as u64,
        commit_failures: crate::metrics::STORE_COMMIT_FAILURES.get(),
        expired_key_refusals: crate::metrics::EXPIRED_KEY_REFUSALS.get(),
        slow_advice_routes: routing::SLOW_ROUTES.get(),
        ..Default::default()
    };
    r.from_metrics(&state.metrics);
    r
}

/// API keys, across every org, used in the last week that expire within days (`crate::alerts::keys_expiring`).
async fn keys_expiring_now(state: &State) -> Result<u64> {
    let store = state.store.read().unwrap().clone();
    let dir = store.directory().await?;
    let usage = state.key_usage(&store).await;
    let keys = dir
        .dir
        .orgs
        .values()
        .flat_map(|o| o.keys.values())
        .map(|k| (k.created_at, k.expires_at, usage.get(&k.sha256).copied()));
    Ok(crate::alerts::keys_expiring(keys, chrono::Utc::now()))
}

/// The state payload this server would send its control plane now (`crate::telemetry`).
fn telemetry_state(state: &State) -> Result<crate::telemetry::Envelope> {
    use crate::telemetry::{CONTRACT, Condition, DeploymentId, Envelope, Payload, Platform};
    let since = state.index_ok.lock().unwrap().unwrap_or(state.started);
    let mut conditions = vec![];
    if state
        .store
        .read()
        .unwrap()
        .directory_metrics()
        .blocked
        .get()
        != 0
    {
        conditions.push(Condition::DirectoryBlocked);
    }
    Ok(Envelope {
        contract: CONTRACT,
        deployment: DeploymentId::from_env()?,
        sent_at: chrono::Utc::now(),
        payload: Payload::State(crate::telemetry::State {
            engine_version: crate::telemetry::EngineVersion::this(),
            directory_event_version: crate::people::directory::EVENT_VERSION,
            platform: Platform::from_env(),
            uptime_seconds: state.started.elapsed().as_secs(),
            health: crate::telemetry::State::health_of(&conditions),
            conditions,
            index_lag_seconds: since.elapsed().as_secs(),
            index_failures: state.metrics.index_failures.get(),
        }),
    })
}

/// The inventory payload this server would send now (`crate::telemetry::inventory`), counting it
/// only when none was counted yet: the count reads every scope's episode sources.
async fn latest_inventory(state: &State) -> Result<crate::telemetry::Envelope> {
    if let Some(e) = state.inventory.lock().unwrap().clone() {
        return Ok(e);
    }
    let e = telemetry_inventory(state).await?;
    *state.inventory.lock().unwrap() = Some(e.clone());
    Ok(e)
}

/// The inventory payload, counted now.
async fn telemetry_inventory(state: &State) -> Result<crate::telemetry::Envelope> {
    use crate::telemetry::{CONTRACT, DeploymentId, Envelope, Payload};
    let store = state.store.read().unwrap().clone();
    let (inventory, by_org) = crate::telemetry::holdings(&store).await?;
    crate::usage::METER.gauges(by_org);
    Ok(Envelope {
        contract: CONTRACT,
        deployment: DeploymentId::from_env()?,
        sent_at: chrono::Utc::now(),
        payload: Payload::Inventory(inventory),
    })
}

/// The advice payload, counted now (`crate::telemetry::advice`): this cell's, and each other cell's orgs' from that
/// cell's newest count in its reports; each org's totals too once the control plane asked for rows per org.
async fn telemetry_advice(state: &State) -> Result<crate::telemetry::Envelope> {
    use crate::telemetry::{CONTRACT, DeploymentId, Envelope, NoteId, Payload};
    let store = state.store.read().unwrap().clone();
    let per_org = state.per_org.load(std::sync::atomic::Ordering::Relaxed);
    let others = others_reports(state).await;
    let advice = crate::telemetry::advice(
        &store,
        &NoteId::salt(),
        per_org,
        cell::me(),
        others
            .iter()
            .filter_map(|r| Some((r.cell.as_str(), r.advice.as_ref()?))),
        cell::of_org,
        chrono::Utc::now(),
    )
    .await?;
    Ok(Envelope {
        contract: CONTRACT,
        deployment: DeploymentId::from_env()?,
        sent_at: chrono::Utc::now(),
        payload: Payload::Advice(advice),
    })
}

/// Whose bucket a request comes out of, and which limit holds it: a service key's own (by its hash), or a
/// person's (by the identity verified; a keys-file key's user, apart from that person's sign-ins). None: the operator's admin key
/// (the deployment's own, which can change anything anyway), or a server that doesn't identify callers.
/// Whose searches a search waits with for its turn ([`ratelimit::Limiter::search`]): the caller its rate limit
/// counts (the same key, or the same person), else the caller's name.
fn search_lane(state: &State, who: &Principal, via: &SignIn) -> String {
    limit_key(state, who, via, false).map_or_else(|| format!("user:{}", who.user()), |(_, id)| id)
}

fn limit_key(
    state: &State,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
) -> Option<(ratelimit::Class, String)> {
    use crate::people::directory::KeyRole;
    if state.fixed() || superuser {
        return None;
    }
    // A platform key's bucket is per tenant: one tenant's load never spends another's.
    if let Some(p) = &via.platform {
        let tenant = via.tenant.as_deref().unwrap_or_default();
        return Some((ratelimit::Class::Default, format!("platform:{p}/{tenant}")));
    }
    if let Some(k) = &via.key {
        let class = match k.role {
            KeyRole::Ingest => ratelimit::Class::Ingest,
            _ => ratelimit::Class::Default,
        };
        return Some((class, format!("key:{}", k.sha256)));
    }
    // A person an org's own provider signed in is that provider's word only: its bucket is apart from
    // the same name signed in elsewhere, so an org's provider can't drain someone else's bucket by
    // minting tokens in their name. (Org names come from the directory.) A keys-file key, bound to no org, is
    // apart from its user's own sign-ins in the same way.
    let via_org = match &via.orgs {
        Some(o) if o.is_empty() && !via.person => " via the keys file".to_string(),
        Some(o) => format!(" via {}", o.iter().cloned().collect::<Vec<_>>().join(",")),
        None => String::new(),
    };
    Some((
        ratelimit::Class::Default,
        format!(
            "user:{}{via_org}",
            crate::people::directory::user_id(who.user())
        ),
    ))
}

/// Audit a request that read memory: its caller, the memory, the route or tool, and what came back
/// ([`Reads::took`]). Recorded in the org the caller belongs to; a caller no org holds (a personal scope) has none.
async fn audit_read(
    state: &State,
    who: Option<&Principal>,
    via: &SignIn,
    scope: &Scope,
    route: &'static str,
    reads: &Reads,
) {
    // The org it is recorded under, from the directory the request was signed in by ([`Store::directory_behind`]),
    // so a read never waits on a directory read for its audit.
    let store = state.store.read().unwrap().clone();
    let Ok(f) = store.directory_behind().await else {
        return;
    };
    let (org, actor, owner) = match &via.key {
        Some(k) => (
            member_org_in(&f, None, via, None),
            k.user(),
            k.owner.as_deref(),
        ),
        None => match who {
            Some(w) => (
                member_org_in(&f, Some(w), via, scope.org_name()),
                w.user().to_string(),
                None,
            ),
            None => return,
        },
    };
    let Some((org, incarnation)) = org else {
        return;
    };
    let (items, episodes) = reads.took();
    // An operator's read is in the operator's view (no org), with the scope it read: the platform keeps who of
    // its support read what, and the org's own audit doesn't show it.
    let org: crate::audit::OrgOf = match operator_reads(via) {
        true => None,
        false => Some((&org, incarnation)),
    };
    state.audit.read(
        org,
        &actor,
        owner,
        &scope.to_string(),
        route,
        items,
        &episodes,
    );
}

/// A service key's use, counted by its org (only an org the directory holds; `-` otherwise) and role.
async fn count_key_use(state: &State, via: &SignIn, org: &str) {
    let role = via.key.as_ref().map_or("file", |k| k.role.as_str());
    let store = state.store.read().unwrap().clone();
    let known = match store.directory_loaded_after(None).await {
        Ok(f) => f.dir.orgs.contains_key(org),
        Err(_) => false,
    };
    state
        .metrics
        .key_uses
        .with_label_values(&[if known { org } else { "-" }, role])
        .inc();
}

/// Row-at-a-time functions over HTTP. `/query` takes a query (see `query`) and returns its answer;
/// `/search` takes (query, k?) and returns facts (each `weak: true` where it only comes nearest a query
/// nothing matches well, [`weak_match`]); `/episode`
/// takes (episode_id, around?, max_chars?) and returns an excerpt of the episode's text centred on
/// `around` (a fact's quote), or null when the episode doesn't exist or isn't visible.
/// A `/search` request's queries start embedding while it waits for its turn ([`crate::search::embed_ahead`]): those
/// of its first few rows, as a Studio search or an agent's sends one or a few.
fn embed_ahead(body: &[u8]) {
    let Ok(req) = serde_json::from_slice::<Value>(body) else {
        return;
    };
    let (rows, arg) = match (req["data"].as_array(), req["calls"].as_array()) {
        (Some(rows), _) => (rows, 1),
        (None, Some(calls)) => (calls, 0),
        _ => return,
    };
    for q in rows
        .iter()
        .take(EMBED_AHEAD_ROWS)
        .filter_map(|r| r[arg].as_str())
    {
        crate::search::embed_ahead(q);
    }
}

/// The rows of a `/search` request whose queries [`embed_ahead`] starts embedding.
const EMBED_AHEAD_ROWS: usize = 4;

async fn search_rows(
    state: &State,
    reads: &Reads,
    who: Option<&Principal>,
    body: &[u8],
    path: &str,
) -> Result<Value> {
    // `/query` and `/document` read the caller's own scope; `/search` and `/episode` every scope read.
    let session: &Session = reads;
    let req: Value = serde_json::from_slice(body)?;
    // Snowflake service functions send {"data": [[row, args...], ...]} and want rows back;
    // BigQuery remote functions send {"calls": [[args...], ...]} and want {"replies": [...]}.
    let (bigquery, rows) = match (req["data"].as_array(), req["calls"].as_array()) {
        (Some(rows), _) => (false, rows),
        (None, Some(calls)) => (true, calls),
        _ => anyhow::bail!(
            "expected {{\"data\": [[row, query, k?]]}} or {{\"calls\": [[query, k?]]}}"
        ),
    };
    let arg = usize::from(!bigquery); // query's position in each row
    anyhow::ensure!(rows.len() <= MAX_ROWS, "too many rows ({})", rows.len());
    if who.is_none() {
        // Rows' callers are checked against who is disabled now, across servers.
        sync_closures(state).await?;
    }
    let store = state.store.read().unwrap().clone();
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        // Internal port (app service functions): the identity the app's wrapper put in the row.
        let row_who = match who {
            Some(_) => None,
            None => Some(row_principal(
                state,
                r.as_array().map_or(&[][..], Vec::as_slice),
            )?),
        };
        let who = who.or(row_who.as_ref()).expect("a principal");
        let result = if path == "/query" {
            // The query is a JSON object, or a JSON string holding one (a SQL VARIANT / STRING).
            let ir = match &r[arg] {
                Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
                v => v.clone(),
            };
            match query::run_json(&store, session, who, &ir).await {
                Ok(v) => v,
                // A mistake in the query goes back to the caller; anything else is logged.
                Err(e) => match e.downcast_ref::<query::QueryError>() {
                    Some(q) => json!({"error": q.0}),
                    None => return Err(e),
                },
            }
        } else if path == "/document" {
            // [key, at?, max?]: the version of a document the caller sees at `at` (µs since the epoch;
            // default now), or null; a key ending in "/" lists the documents under it instead.
            let key = r[arg].as_str().unwrap_or_default();
            let at = r[arg + 1].as_i64().filter(|t| *t >= 0);
            let max = r[arg + 2].as_u64().unwrap_or(20_000).clamp(200, 100_000) as usize;
            if key.is_empty() || key.ends_with('/') {
                json!(session.documents(who, key, at))
            } else {
                match session.document(&store, who, key, at).await? {
                    Some((id, t, body)) => json!({
                        "document": key,
                        "episode_id": id,
                        "occurred_at": t,
                        "text": excerpt(&String::from_utf8_lossy(&body), None, max),
                    }),
                    None => Value::Null,
                }
            }
        } else if path == "/episode" {
            let eid = r[arg].as_str().unwrap_or_default();
            let max = r[arg + 2].as_u64().unwrap_or(4000).clamp(200, 20_000) as usize;
            reads
                .episode_body(&store, who, eid)
                .await?
                .map(|(_, b)| {
                    json!(excerpt(
                        &String::from_utf8_lossy(&b),
                        r[arg + 1].as_str(),
                        max
                    ))
                })
                .unwrap_or(Value::Null)
        } else {
            let query = r[arg].as_str().unwrap_or_default();
            let k = r[arg + 1].as_u64().unwrap_or(10).min(MAX_K as u64) as usize;
            // optional: what was true at this time (µs since epoch); default now; negative = all history
            let valid_at = match r[arg + 2].as_i64() {
                Some(t) if t < 0 => None,
                Some(t) => Some(t),
                None => Some(i64::MAX),
            };
            // optional: also return each fact's best-matching source passage, this many chars
            let snippet_chars = r[arg + 3].as_u64().unwrap_or(0).min(4000) as usize;
            // optional: which page, as an offset or the cursor a previous page returned; the answer is then
            // {"hits", "cursor"} (the cursor of the next page, or null)
            let page = &r[arg + 4];
            let (hits, next, _, _) = facts(
                reads,
                &store,
                who,
                query,
                k,
                valid_at,
                None,
                snippet_chars,
                page,
                false,
                &[],
                None,
                false,
            )
            .await?;
            match page {
                Value::Null => json!(hits),
                _ => json!({"hits": hits, "cursor": next}),
            }
        };
        if result.get("error").is_none() {
            let op = match path {
                "/episode" | "/document" => crate::usage::Op::Read,
                _ => crate::usage::Op::Search,
            };
            crate::usage::METER.op(op, who.user());
        }
        out.push(if bigquery {
            result
        } else {
            json!([r[0], result])
        });
    }
    Ok(if bigquery {
        json!({ "replies": out })
    } else {
        json!({ "data": out })
    })
}

/// The best-matching facts as JSON, as the principal may see them.
/// Top-`k` facts for `query` valid at `valid_at` (None = any time), each with its source
/// episode's best-matching `snippet_chars` passage for up to SNIPPET_EPISODES distinct episodes.
/// The names `query` asks about (`AI-VeriSim`, `AutoDrive`, `IDPS`, `5G`: a word with a capital past its first
/// letter, a digit, or a hyphen or underscore between letters) that no fact or source text the reader may see mentions, as
/// `hits` and a search for each name alone find. Plain words never count: a search for them always finds
/// something near. At most four names, of a query of at most 300 characters: each name
/// costs two searches.
/// Passages `search_memory` adds to its facts: at most this many, each this many characters around the match.
const PASSAGES: usize = 5;
const PASSAGE_CHARS: usize = 600;
/// Episodes not read for facts yet that a dated search names, newest first ([`crate::arrivals`]).
const ARRIVALS_LISTED: usize = 5;

/// `search_memory`'s `episode_type`: a type's name or a list of them, each one that exists.
fn episode_kinds(v: &Value) -> std::result::Result<Vec<&'static str>, String> {
    let names: Vec<&str> = match v {
        Value::Null => vec![],
        Value::String(s) if s.is_empty() => vec![],
        Value::String(s) => vec![s.as_str()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => return Err("episode_type is a type's name or a list of them".into()),
    };
    names
        .into_iter()
        .map(|n| {
            crate::episode_types::by_name(n)
                .map(|t| t.name())
                .map_err(|e| e.to_string())
        })
        .collect()
}

/// The best passages for `query`, for [`uncited_passages`] to pick from: only of episodes that occurred in
/// `when` (from, to), as the search's dates keep its facts ([`occurred_window`]), ranked as of its end.
/// Independent of the facts found, so it runs while they are searched.
async fn passage_pool(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    query: &str,
    when: (Option<i64>, Option<i64>),
) -> Result<reads::Scoped<search::passages::PassageHit>> {
    if query.trim().is_empty() {
        return Ok(reads::Scoped {
            items: vec![],
            from: HashMap::new(),
        });
    }
    let rank = search::Rank {
        as_of: Some(when.1.unwrap_or_else(|| reads.now())),
        diverse: true,
        group: 0,
        classic: false,
    };
    let filter = search::passages::PassageFilter {
        occurred_from: when.0,
        occurred_to: when.1,
        ..Default::default()
    };
    let found = reads
        .passages(store, who, Some(query), &filter, PASSAGES * 4, rank)
        .await;
    crate::phases::mark("passage search");
    found
}

/// [`passage_pool`]'s passages from episodes none of `hits` cites (of `kinds`, when given), one per episode,
/// each cut to the window that matches best.
fn uncited_passages(
    reads: &Reads,
    query: &str,
    found: reads::Scoped<search::passages::PassageHit>,
    hits: &[Value],
    kinds: &[&str],
) -> Vec<Value> {
    let reads::Scoped { items: found, from } = found;
    let cited: HashSet<&str> = hits
        .iter()
        .flat_map(|h| h["source_episodes"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    // A passage near in meaning alone isn't an answer (a search always finds something near): it must say
    // one of the query's words.
    let words = search::stems(query);
    let mut seen = HashSet::new();
    let mut out = vec![];
    for p in found {
        let e = &p.passage.episode_id;
        let kind = reads.episode_type(e);
        if cited.contains(e.as_str())
            || (!kinds.is_empty() && !kind.is_some_and(|k| kinds.contains(&k)))
            || search::stems(&p.passage.text).is_disjoint(&words)
            || !seen.insert(e.clone())
        {
            continue;
        }
        // A whole thread or call kept as JSON reads as its lines (`[0] Dana Reyes: …`).
        let text = kind
            .and_then(|k| crate::episode_types::by_name(k).ok())
            .filter(|_| p.passage.text.trim_start().starts_with('{'))
            .and_then(|t| {
                let ep = crate::Episode::new(&p.passage.source, p.passage.text.as_bytes(), &[]);
                t.units(&ep).ok()
            })
            .map(|u| crate::episode_types::render(&u))
            .unwrap_or_else(|| p.passage.text.clone());
        let mut v = json!({
            "episode_id": e, "episode_type": kind, "source": p.passage.source,
            "occurred_at": p.passage.occurred_at, "score": p.score,
            "text": best_window(&text, query, PASSAGE_CHARS),
        });
        if reads.fans_out() {
            v["scope"] = json!(reads.scope_of(&from, e).to_string());
        }
        out.push(v);
        if out.len() == PASSAGES {
            break;
        }
    }
    out
}

/// What arrived in a dated search's window as its JSON answer carries it ([`crate::arrivals`]): the window
/// (`from`, `to`, microseconds), how many episodes, per kind of source how many, the latest one's time and how many
/// no extraction has read for facts yet (`unread`), and the newest of those (`unread_episodes`), each naming its
/// scope when more than the caller's own is read.
fn arrived_json(
    reads: &Reads,
    a: &crate::arrivals::Arrivals,
    from: &HashMap<String, usize>,
    when: (Option<i64>, Option<i64>),
) -> Value {
    let kinds: Vec<Value> = a
        .kinds
        .iter()
        .map(|k| json!({"kind": k.kind, "episodes": k.episodes, "latest": k.latest, "unread": k.unread}))
        .collect();
    let unread: Vec<Value> = a
        .listed
        .iter()
        .map(|u| {
            let mut v = json!({"episode_id": u.episode_id, "source": u.source, "occurred_at": u.occurred_at,
                               "title": u.title});
            if reads.fans_out() {
                v["scope"] = json!(reads.scope_of(from, &u.episode_id).to_string());
            }
            v
        })
        .collect();
    json!({"from": when.0, "to": when.1, "episodes": a.episodes, "by_kind": kinds, "unread": a.unread,
           "unread_episodes": unread})
}

/// Whether a query word names something memory either mentions or doesn't (`AI-VeriSim`, `AutoDrive`, `IDPS`,
/// `select_organization`): a capital past its first letter, letters and digits together, or a snake_case
/// identifier. Not a date or a range of numbers (`2023-04-28`, `6-8`: a fact's date is its valid_from, never its
/// text, so no text check finds one; dates go to as_of or start_date/end_date), and not a lowercase hyphenated
/// word (`co-lead`, `post-meeting`), which source text spells many ways.
fn names_a_thing(w: &str) -> bool {
    let tail_cap = w.chars().skip(1).any(char::is_uppercase);
    let digit = w.chars().any(|c| c.is_ascii_digit()) && w.chars().any(char::is_alphabetic);
    let snake = w.split('_').filter(|p| !p.is_empty()).count() > 1;
    w.chars().count() >= 3 && (tail_cap || digit || snake)
}

async fn unmentioned(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    query: &str,
    hits: &[Value],
) -> Result<Vec<String>> {
    const MAX_NAMES: usize = 4;
    const MAX_NAMED_QUERY: usize = 300;
    if query.chars().count() > MAX_NAMED_QUERY {
        return Ok(vec![]);
    }
    let names: Vec<String> = query
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_'))
        .map(|w| w.strip_suffix("'s").unwrap_or(w).trim_matches(['-', '_']))
        .filter(|w| names_a_thing(w))
        .map(String::from)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .take(MAX_NAMES)
        .collect();
    let says = |text: &str, name: &str| text.to_lowercase().contains(&name.to_lowercase());
    let in_hit = |h: &Value, name: &str| {
        ["entity", "value", "quote"]
            .iter()
            .any(|k| h[*k].as_str().is_some_and(|t| says(t, name)))
    };
    let rank = search::Rank {
        as_of: None,
        diverse: false,
        group: 0,
        classic: false,
    };
    // Each name at once, and its facts and source text at once: each is a search of its own, with an embedding of
    // its own, and one after another they cost a search what the search itself did.
    let checked = futures::future::try_join_all(
        names
            .into_iter()
            .filter(|name| !hits.iter().any(|h| in_hit(h, name)))
            .map(|name| async move {
                // Mentioned in any scope read is mentioned.
                let any = search::passages::PassageFilter::default();
                let (facts, passages) = tokio::join!(
                    reads.search(store, who, &name, 5, None, None, rank),
                    reads.passages(store, who, Some(&name), &any, 5, rank,)
                );
                let in_facts = facts?.items.iter().any(|h| {
                    [h.fact.entity.as_str(), h.fact.value.as_str()]
                        .into_iter()
                        .chain(h.fact.quote.as_deref())
                        .any(|t| says(t, &name))
                });
                let in_text = passages?.items.iter().any(|p| says(&p.passage.text, &name));
                anyhow::Ok((!in_facts && !in_text).then_some(name))
            }),
    )
    .await?;
    Ok(checked.into_iter().flatten().collect())
}

/// The episodes a search's dates keep (from, to), from what [`search_dates`] returns: occurred on or after
/// `start_date`, and by `as_of` or `end_date`, whichever is earlier. The source text a search adds keeps to
/// them, as its facts do.
fn occurred_window(window: &[search::Filter], rank_at: Option<i64>) -> (Option<i64>, Option<i64>) {
    let mut when = (None, rank_at);
    for f in window {
        if let search::Filter::Cmp(search::Col::ValidFrom, op, search::Lit::Int(t)) = f {
            match op {
                search::Op::Ge => when.0 = Some(*t),
                search::Op::Le => when.1 = Some(when.1.map_or(*t, |u| u.min(*t))),
                _ => {}
            }
        }
    }
    when
}

/// `search_memory`'s dates, as (valid_at, rank_at, filters): `as_of` (the call's, else the connection's
/// `default_as_of`) reads the memory as it stood then and ranks recency against it; `start_date` and
/// `end_date` keep facts first stated in that window. A plain date as `as_of` or `end_date` covers that
/// whole day. With a window and no `as_of`, superseded facts stated in it count too (what was said then),
/// ranked as of the window's end.
fn search_dates(
    args: &Value,
    default_as_of: Option<&str>,
) -> Result<(Option<i64>, Option<i64>, Vec<search::Filter>)> {
    let date = |k: &str| args[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    let day_end = |s: &str, k: &str| -> Result<i64> {
        let bad = |_| {
            ToolError(format!(
                "{k}: {s:?} is not a date (YYYY-MM-DD) or an RFC 3339 time"
            ))
        };
        match chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            // The day after the last chrono can name has no start: not a date anyone means.
            Ok(d) => match d.checked_add_days(chrono::Days::new(1)) {
                Some(next) => Ok(query::schema::day_micros(next) - 1),
                None => Err(ToolError(format!("{k}: {s:?} is out of range")).into()),
            },
            Err(_) => Ok(query::schema::parse_instant(s).map_err(bad)?),
        }
    };
    let as_of = match date("as_of").or(default_as_of) {
        Some(s) => Some(day_end(s, "as_of")?),
        None => None,
    };
    let start = match date("start_date") {
        Some(s) => Some(query::schema::parse_instant(s).map_err(|_| {
            ToolError(format!(
                "start_date: {s:?} is not a date (YYYY-MM-DD) or an RFC 3339 time"
            ))
        })?),
        None => None,
    };
    let end = match date("end_date") {
        Some(s) => Some(day_end(s, "end_date")?),
        None => None,
    };
    if let (Some(a), Some(b)) = (start, end)
        && a > b
    {
        return Err(ToolError("start_date is after end_date".into()).into());
    }
    let window = start.is_some() || end.is_some();
    let filters = [(start, search::Op::Ge), (end, search::Op::Le)]
        .into_iter()
        .filter_map(|(t, op)| {
            t.map(|t| search::Filter::Cmp(search::Col::ValidFrom, op, search::Lit::Int(t)))
        })
        .collect();
    let valid_at = match (as_of, window) {
        (Some(t), _) => Some(t),
        (None, true) => None,
        (None, false) => Some(i64::MAX),
    };
    Ok((valid_at, as_of.or(end), filters))
}

/// Where a page starts: an offset, or a cursor (`<offset>.<fingerprint>.<pins>`) a previous page of the search
/// with this `fingerprint` returned, with the pins it reads as of (one per scope read, `~` between).
fn page_start(page: &Value, fingerprint: &str) -> Result<(usize, Option<Vec<crate::PagePin>>)> {
    let again = || -> anyhow::Error {
        ToolError("cursor is the value a previous page returned".into()).into()
    };
    match page {
        Value::Null => Ok((0, None)),
        Value::Number(n) => Ok((n.as_u64().unwrap_or(0) as usize, None)),
        Value::String(c) => match c.splitn(3, '.').collect::<Vec<_>>().as_slice() {
            [n, fp, pin] if *fp == fingerprint => match (n.parse(), reads::decode_pins(pin)) {
                (Ok(n), Some(p)) => Ok((n, Some(p))),
                _ => Err(again()),
            },
            [_, _, _] => Err(ToolError("cursor belongs to a different search".into()).into()),
            _ => Err(again()),
        },
        _ => Err(ToolError("page is an offset or a cursor".into()).into()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn facts(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
    rank_at: Option<i64>,
    snippet_chars: usize,
    page: &Value,
    explain: bool,
    tags: &[String],
    filter: Option<&search::Filter>,
    judge: bool,
) -> Result<(
    Vec<Value>,
    Option<String>,
    Vec<(String, Vec<String>)>,
    Vec<Value>,
)> {
    let started = std::time::Instant::now();
    // Judged (a first prompt's recall, [`crate::recall_judge`]): a wider pool, judged down to `k` before the hits
    // are filled in, as one page.
    let wide = match judge {
        true => k.max(crate::recall_judge::POOL),
        false => k,
    };
    // A page: an offset, or a cursor (`<offset>.<fingerprint>.<pins>`) that reads what its first page read.
    let fingerprint = {
        use sha2::Digest;
        let mut asked = json!([
            query,
            valid_at,
            rank_at,
            tags,
            filter.map(|f| format!("{f:?}"))
        ]);
        // Read across scopes, a cursor names them: one from a search of other scopes is another search's.
        if reads.fans_out() {
            asked
                .as_array_mut()
                .unwrap()
                .push(json!(reads.scope_names()));
        }
        let h = sha2::Sha256::digest(asked.to_string().as_bytes());
        crate::auth::hex(&h)[..16].to_string()
    };
    let (offset, pin) = page_start(page, &fingerprint)?;
    // The query's informative words, as an explanation counts those a fact shares.
    let terms = search::fact_terms(query).len();
    if offset + k > MAX_DEPTH {
        return Err(ToolError(format!("a search pages to {MAX_DEPTH} facts at most")).into());
    }
    // A paged search's first page pins what it reads the same way, so its cursor names exactly that.
    let pin = match (pin, page) {
        (Some(p), _) => Some(p),
        (None, Value::Null) => None,
        (None, _) => Some(reads.pins(store, reads.now()).await?),
    };
    let reads = match &pin {
        Some(p) => reads.resume(store, p).await?,
        None => reads.clone(),
    };
    let session: &Session = &reads;
    let now = session.now();
    // The scope's admins may have asked for the earlier ranking (`Settings::classic_ranking`).
    let classic = store
        .directory()
        .await
        .is_ok_and(|d| d.dir.ranks_classic(session.scope()));
    // Newer facts rank a little higher, as of `rank_at`, else `valid_at` when it is a time, else as of the
    // session's time.
    let rank = search::Rank {
        as_of: Some(
            rank_at
                .or(valid_at.filter(|&t| t < i64::MAX))
                .unwrap_or(now),
        ),
        diverse: false,
        // Each hit brings its entity's other facts from its source episodes, as `facts` (one slot of `k`),
        // unless the scope ranks the classic way.
        group: match classic {
            true => 0,
            false => search::knob("GROUP", search::GROUP as f32) as usize,
        },
        classic,
    };
    // Only facts carrying every tag asked for, and matching `filter`, before ranking.
    let mut only: Vec<search::Filter> = tags
        .iter()
        .map(|t| search::Filter::Contains(search::Col::Tags, format!(",{t},")))
        .collect();
    only.extend(filter.cloned());
    // Each scope read is searched with this scope's ranking, and the hits merged (`Reads::search`).
    let only = (!only.is_empty()).then_some(search::Filter::And(only));
    // With `explain`, the candidates the caller may read that aren't hits, and why (never one they may not read).
    let (
        reads::Scoped {
            items: mut found,
            from,
        },
        mut missed,
    ) = reads
        .search_why(
            store,
            who,
            query,
            offset + wide + 1,
            valid_at,
            only.as_ref(),
            rank,
            explain,
        )
        .await?;
    crate::phases::mark("fact search");
    let more = found.len() > offset + k;
    // The hit past this page is one ranked below it; those of earlier pages were shown there.
    if explain && let Some(h) = found.get(offset + k) {
        let i = from.get(&h.fact.fact_id).copied().unwrap_or(0);
        let cut = search::Cut::Below;
        missed.push((
            i,
            search::Miss {
                hit: h.clone(),
                cut,
            },
        ));
    }
    let shown_before: HashSet<String> = found
        .iter()
        .take(offset)
        .flat_map(|h| std::iter::once(&h.fact).chain(&h.group))
        .map(|f| f.fact_id.clone())
        .collect();
    missed.retain(|(_, m)| !shown_before.contains(&m.hit.fact.fact_id));
    let found: Vec<_> = found.drain(..).skip(offset).take(wide).collect();
    let found = match judge {
        true => {
            let lines = |h: &search::Hit| {
                std::iter::once(&h.fact)
                    .chain(&h.group)
                    .map(crate::recall_judge::line)
                    .collect()
            };
            // A moved hit keeps only its facts the model is sure of.
            let narrow = |h: &mut search::Hit, keep: &[bool]| {
                let mut i = 0;
                h.group.retain(|_| {
                    i += 1;
                    keep.get(i - 1).copied().unwrap_or(false)
                });
            };
            let kept =
                crate::recall_judge::judged(query, found, k, started.elapsed(), lines, narrow)
                    .await;
            crate::phases::mark("recall judged");
            kept
        }
        false => found,
    };
    let next = match (more && !judge, pin) {
        (false, _) => None,
        (true, Some(p)) => Some(format!(
            "{}.{fingerprint}.{}",
            offset + k,
            reads::encode_pins(&p)
        )),
        (true, None) => Some(format!(
            "{}.{fingerprint}.{}",
            offset + k,
            reads::encode_pins(&reads.pins(store, now).await?)
        )),
    };
    let mut snippets: HashMap<String, Option<String>> = HashMap::new();
    let mut hits = Vec::with_capacity(found.len());
    // Each fact's feedback, as its readers see it (a tally and the reasons, never who).
    let ids: Vec<(String, Vec<String>)> = found
        .iter()
        .map(|h| {
            let sources = h.fact.source_episodes.iter().map(String::from).collect();
            (h.fact.fact_id.clone(), sources)
        })
        .collect();
    let tallies = reads.tallies(store, who, &ids).await?;
    // What has gone stale or overdue, where the scope asks (`crate::freshness`): said beside the fact.
    let shown: Vec<&crate::Fact> = found
        .iter()
        .flat_map(|h| std::iter::once(&h.fact).chain(&h.group))
        .collect();
    let marks = reads.marks(store, who, &shown, valid_at, false).await?;
    // And what another fact says against one, where the scope keeps conflicts (`crate::conflicts`).
    let conflicts = reads.conflicts(store, who, &shown, valid_at).await?;
    // A claim of absence what arrived since contradicts is left out of a read as of now (`crate::absence`): its id
    // and episodes are returned, so its episodes' text is left out with it.
    let (found, gone): (Vec<_>, Vec<_>) = found.into_iter().partition(|h| {
        valid_at != Some(i64::MAX)
            || !matches!(
                marks.get(&h.fact.fact_id),
                Some(crate::freshness::Mark::Contradicted { .. })
            )
    });
    if explain {
        for h in &gone {
            let i = from.get(&h.fact.fact_id).copied().unwrap_or(0);
            let cut = search::Cut::Contradicted;
            missed.push((
                i,
                search::Miss {
                    hit: h.clone(),
                    cut,
                },
            ));
        }
    }
    let gone: Vec<(String, Vec<String>)> = gone
        .into_iter()
        .map(|h| {
            let sources = h.fact.source_episodes.iter().map(String::from).collect();
            (h.fact.fact_id, sources)
        })
        .collect();
    // An explanation names where each fact came from: its first episode's source and time, where the caller may
    // read that episode in their own scope.
    let sources: HashMap<String, (String, i64)> = match explain {
        true => {
            let ids: Vec<String> = found
                .iter()
                .map(|h| &h.fact)
                .chain(missed.iter().map(|(_, m)| &m.hit.fact))
                .filter_map(|f| f.source_episodes.first().map(String::from))
                .collect();
            session.episode_sources(store, who, &ids).await?
        }
        false => HashMap::new(),
    };
    let source_json = |f: &crate::Fact| {
        f.source_episodes.first().and_then(|e| {
            sources
                .get(e.as_str())
                .map(|(source, at)| json!({"episode_id": e, "source": source, "occurred_at": at}))
        })
    };
    for h in &found {
        let mut v = json!({
            "entity": h.fact.entity, "predicate": h.fact.predicate, "value": h.fact.value,
            "valid_from": h.fact.valid_from, "valid_to": h.fact.valid_to, "fact_id": h.fact.fact_id,
            "source_episodes": h.fact.source_episodes, "quote": h.fact.quote, "score": h.score,
            "written_by": h.written_by,
        });
        // Read across scopes, each hit names the one it is from.
        if reads.fans_out() {
            v["scope"] = json!(reads.scope_of(&from, &h.fact.fact_id).to_string());
        }
        if !h.fact.tags.is_empty() {
            v["tags"] = json!(h.fact.tags);
        }
        if let Some(t) = tallies.get(&h.fact.fact_id) {
            v["feedback"] = t.to_json();
        }
        if let Some(m) = marks.get(&h.fact.fact_id) {
            v["freshness"] = m.to_json(&h.fact.predicate);
        }
        if let Some(c) = conflicts.get(&h.fact.fact_id) {
            v["conflict"] = c.to_json();
        }
        origin_json(&mut v, h.origin, h.fact.valid_from);
        // Only the best of what matched poorly (`weak_match`): the score ranks this answer's facts against each
        // other, so the nearest facts to a query nothing matches still score high.
        if weak_match(h.terms_matched, h.distance) {
            v["weak"] = json!(true);
        }
        // How many independent sources say it (`crate::corroboration`): for the reader, never for ranking.
        let group: Vec<&crate::Fact> = h.group.iter().collect();
        v["corroboration"] = json!(reads.corroboration(who, &h.fact, &group));
        for (k, x) in [("unit", &h.fact.unit), ("time_basis", &h.fact.time_basis)] {
            if let Some(x) = x {
                v[k] = json!(x);
            }
        }
        if let Some(c) = crate::cite_json(&h.fact) {
            v["cite"] = c;
        }
        if let Some(t) = h
            .fact
            .source_episodes
            .first()
            .and_then(|e| reads.episode_type(e))
        {
            v["episode_type"] = json!(t);
        }
        if explain {
            // Why it ranked here: its rank, the signals the ranking scored it by and each one's part of the score.
            v["explain"] = why_json(h, offset + hits.len() + 1, terms);
            if let Some(s) = source_json(&h.fact) {
                v["source"] = s;
            }
        }
        if !h.group.is_empty() {
            v["facts"] = json!(
                h.group
                    .iter()
                    .map(|f| {
                        let mut g = json!({
                            "entity": f.entity, "predicate": f.predicate, "value": f.value,
                            "valid_from": f.valid_from, "valid_to": f.valid_to, "fact_id": f.fact_id,
                            "source_episodes": f.source_episodes, "quote": f.quote,
                        });
                        if let Some(m) = marks.get(&f.fact_id) {
                            g["freshness"] = m.to_json(&f.predicate);
                        }
                        if let Some(c) = conflicts.get(&f.fact_id) {
                            g["conflict"] = c.to_json();
                        }
                        origin_json(&mut g, reads.fact_origin(f), f.valid_from);
                        let with: Vec<&crate::Fact> =
                            std::iter::once(&h.fact).chain(&h.group).collect();
                        g["corroboration"] = json!(reads.corroboration(who, f, &with));
                        g
                    })
                    .collect::<Vec<_>>()
            );
        }
        if snippet_chars > 0
            && let Some(src) = h.fact.source_episodes.first()
        {
            if !snippets.contains_key(src.as_str()) && snippets.len() < SNIPPET_EPISODES {
                // the reader's own access applies: an episode they can't see gives no text
                let body = reads.episode_body(store, who, src).await?;
                let text = body
                    .map(|(_, b)| best_window(&String::from_utf8_lossy(&b), query, snippet_chars));
                snippets.insert(src.to_string(), text);
            }
            if let Some(Some(t)) = snippets.get(src.as_str()) {
                v["source_snippet"] = json!(t);
            }
        }
        hits.push(v);
    }
    let missed = match explain {
        true => {
            let mut out = missed_json(&reads, store, who, missed, terms, valid_at).await?;
            for v in out.iter_mut() {
                let first = v["source_episodes"][0].as_str().map(String::from);
                if let Some((source, at)) = first.as_ref().and_then(|e| sources.get(e)) {
                    v["source"] = json!({"episode_id": first, "source": source, "occurred_at": at});
                }
            }
            out
        }
        false => vec![],
    };
    Ok((hits, next, gone, missed))
}

/// Why a fact ranked where it did, as an explained search answers it (`explain`): its rank (none for a miss), its
/// score, how keyword and meaning were fused, and each signal the ranking scored it by with its part of the score:
/// keyword (its BM25 and how many of the query's `terms` informative words it shares), meaning (its cosine
/// similarity), its origin's scale, and the time the query names; recency only where the scope ranks by it. The
/// old flat fields (`bm25`, `distance`, ...) are kept for earlier readers.
fn why_json(h: &search::Hit, rank: usize, terms: usize) -> Value {
    let p = &h.parts;
    let mut v = json!({
        "score": h.score, "fusion": (!p.fusion.is_empty()).then_some(p.fusion),
        "signals": {
            "keyword": {"part": p.keyword, "bm25": h.bm25, "terms_matched": h.terms_matched, "terms": terms},
            "meaning": {"part": p.meaning, "similarity": p.similarity},
            "origin": {"scale": p.origin, "origin": h.origin.map(|o| o.name())},
            "time": {"in_window": h.in_window, "scale": p.time, "first": p.time_first},
        },
        "bm25": h.bm25, "terms_matched": h.terms_matched, "distance": h.distance,
        "recency": h.recency, "from_tail": h.from_tail, "in_window": h.in_window,
    });
    if rank > 0 {
        v["rank"] = json!(rank);
    }
    if h.recency != 1.0 {
        v["signals"]["recency"] = json!({"scale": h.recency});
    }
    v
}

/// What an explained search found that the caller may read but didn't return, best ranked first and at most
/// [`search::MISSES`]: each fact as a hit is shown, with why it was cut (`cut`, and `by`, the fact that replaced it
/// or was shown instead, where there is one) and how it scored. Every one was a candidate of the caller's own
/// search, so one they may not read is never among them, nor counted.
async fn missed_json(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    missed: Vec<(usize, search::Miss)>,
    terms: usize,
    valid_at: Option<i64>,
) -> Result<Vec<Value>> {
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut misses = vec![];
    for (i, m) in missed {
        if at.contains_key(&m.hit.fact.fact_id) {
            continue;
        }
        at.insert(m.hit.fact.fact_id.clone(), i);
        misses.push(m);
    }
    let misses = search::bounded(misses);
    let shown: Vec<&crate::Fact> = misses.iter().map(|m| &m.hit.fact).collect();
    let marks = reads.marks(store, who, &shown, valid_at, false).await?;
    Ok(misses
        .iter()
        .map(|m| {
            let f = &m.hit.fact;
            let mut v = json!({
                "entity": f.entity, "predicate": f.predicate, "value": f.value,
                "valid_from": f.valid_from, "valid_to": f.valid_to, "fact_id": f.fact_id,
                "source_episodes": f.source_episodes, "quote": f.quote,
                "written_by": m.hit.written_by,
                "cut": m.cut.name(), "by": m.cut.by(),
                "explain": why_json(&m.hit, 0, terms),
            });
            if reads.fans_out() {
                v["scope"] = json!(reads.scope_at(at[&f.fact_id]).to_string());
            }
            if let Some(mk) = marks.get(&f.fact_id) {
                v["freshness"] = mk.to_json(&f.predicate);
            }
            origin_json(&mut v, m.hit.origin, f.valid_from);
            v
        })
        .collect())
}

/// Whether a fact search's hit matches its query only weakly: it holds none of the query's informative words
/// ([`search::fact_terms`]) and its meaning is no nearer the query's than what an unrelated text reaches with the
/// embedding model (`unrelated_similarity`, or `AMPUP_MEMORY_RANK_WEAK_SIMILARITY`). A search always answers its best
/// `k` and ranks them against each other, so a query nothing in memory matches still answers facts that score well;
/// this says which are only the nearest of nothing. Said, never dropped: a paraphrase's best hit sits close above a
/// nonsense word's. With OpenAI's text-embedding-3-small over one team's memory of 11k sources, a nonsense word's
/// nearest facts shared none of its words, while every real query's hits shared a word with it.
fn weak_match(terms_matched: usize, distance: Option<f32>) -> bool {
    // Squared L2 between unit vectors: cosine is 1 - d/2.
    let similarity = distance.map(|d| (1.0 - d / 2.0).max(0.0));
    let floor = || {
        search::knob(
            "WEAK_SIMILARITY",
            search::embed::provider().unrelated_similarity(),
        )
    };
    terms_matched == 0 && similarity.is_none_or(|s| s < floor())
}

/// A fact's origin in a JSON answer ([`crate::origin`]): `origin`, and for an agent's the `origin_note` a text answer
/// shows beside it.
fn origin_json(v: &mut Value, origin: Option<crate::origin::Origin>, valid_from: i64) {
    if let Some(o) = origin {
        v["origin"] = json!(o.name());
        if let Some(n) = o.note(valid_from) {
            v["origin_note"] = json!(n);
        }
    }
}

/// The `n`-char window of `body` holding the most of the query's informative terms (half-window steps).
pub fn best_window(body: &str, query: &str, n: usize) -> String {
    let chars: Vec<char> = body.chars().collect();
    if chars.len() <= n {
        return body.to_string();
    }
    let at = best_window_at(&chars, query, n);
    chars[at..at + n].iter().collect()
}

/// Where [`best_window`]'s `n` characters of `chars` (longer than `n`) start.
pub(crate) fn best_window_at(chars: &[char], query: &str, n: usize) -> usize {
    let terms: Vec<String> = search::terms(query)
        .into_iter()
        .filter(|t| search::informative(t))
        .collect();
    let hits = |w: &str| {
        let w = w.to_lowercase();
        terms
            .iter()
            .map(|t| w.matches(t.as_str()).count())
            .sum::<usize>()
    };
    let (mut best, mut at) = (0, 0);
    for start in (0..chars.len() - n + 1).step_by((n / 2).max(1)) {
        let h = hits(&chars[start..start + n].iter().collect::<String>());
        if h > best {
            (best, at) = (h, start);
        }
    }
    at
}

/// Where `remember_memory` puts what it is given.
#[derive(Clone, Copy, PartialEq)]
enum Writes {
    /// Nowhere: the tool isn't offered.
    No,
    /// The BigQuery inbox (`AMPUP_MEMORY_INBOX_TABLE`); facts are extracted at the next ingest.
    Inbox,
    /// The selected org's or team's memory, as a source episode.
    Scope,
}

/// MCP over streamable HTTP, stateless: one JSON-RPC message in, one JSON response out (`None`
/// for notifications). Same principal and limits as `/search`. `writes`: where `remember_memory` writes;
/// `via` says whether this caller may write (a reader key may not) and read (an ingest key may not).
async fn mcp(
    state: &Arc<State>,
    reads: &Reads,
    who: &Principal,
    (writes, via): (Writes, &SignIn),
    (as_of, browser, hooked): (Option<&str>, bool, bool),
    (acting, app, hook): (bool, &str, bool),
    body: &[u8],
) -> Option<Value> {
    // The caller's own scope: every tool but search_memory and get_episode reads and writes it alone.
    let session: &Session = reads;
    let scope = session.scope();
    let (may_read, may_write) = (via.may_read(), via.may_write());
    // Whether this caller keeps sessions here: where the memory is written, and only by one who may write (a viewer
    // or a reader key opens none), so their tools and instructions never send them to start_session.
    // A held key keeps its sessions too, in the held queue (`held`): what it records waits for approval.
    let held = via.held.as_deref().filter(|_| writes == Writes::Scope);
    let sessions = writes == Writes::Scope && (may_write || held.is_some());
    let req: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let id = req.get("id").cloned()?; // no id: a notification
    let ok = |result: Value| Some(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    let err = |code: i64, message: &str| {
        Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
    };
    let text = |t: String, is_error: bool| json!({"content": [{"type": "text", "text": t}], "isError": is_error});
    match req["method"].as_str().unwrap_or_default() {
        "initialize" if !may_read => ok(json!({
            "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": crate::naming::MCP_SERVER, "version": env!("CARGO_PKG_VERSION")},
            "instructions": "Memory, write only: remember_memory adds text to it. This key reads nothing.",
        })),
        "initialize" => {
            let listed = Listed::from_env();
            let store = state.store.read().unwrap().clone();
            // What memory is for, with no call order, where the scope asks (`purpose`).
            let purpose = purpose::asks(&store, scope).await;
            let mut instructions = if listed == Listed::Default && purpose {
                purpose::reading(offers_advice(&listed), sessions)
            } else if listed == Listed::Default {
                loop_instructions(offers_advice(&listed), sessions)
            } else {
                "Memory: facts extracted from the organization's conversations, documents \
                and systems, each citing its source episodes. query_memory filters typed entities (its \
                description lists this memory's types); search_memory is free-text search over facts; \
                read an episode when you need the source text."
                .to_string()
            };
            // Where sessions are kept, the lifecycle comes first: a client may read only the instructions' start.
            if sessions {
                let shared_at = crate::keep::people_in(&store, scope).await;
                instructions = format!(
                    "{}\n\n{instructions}",
                    if hooked {
                        hooked_instructions(offers_advice(&listed), shared_at)
                    } else if purpose {
                        purpose::lifecycle(offers_advice(&listed), shared_at)
                    } else {
                        lifecycle_instructions(offers_advice(&listed), shared_at)
                    }
                );
            }
            // What this org told `memstore org init` it wants from memory.
            if let Some(org) = scope.org_name()
                && let Ok(dir) = crate::people::directory::Directory::load(&store).await
                && let Some(p) = dir.orgs.get(org).and_then(|o| o.profile.as_ref())
            {
                instructions = format!("{}\n\n{instructions}", p.instructions(org));
            }
            ok(json!({
                "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": crate::naming::MCP_SERVER, "version": env!("CARGO_PKG_VERSION")},
                "instructions": instructions,
            }))
        }
        "ping" => ok(json!({})),
        "tools/list" => {
            let listed = Listed::from_env();
            let mut tools = if may_read {
                // The schema, so an agent can ask for its predicates by name. Only query_memory's description
                // shows it: unlisted, it isn't read.
                let served = if listed.offers("query_memory") {
                    session.schema()
                } else {
                    None
                };
                tools(served.as_deref())
            } else {
                json!([])
            };
            if (may_write && writes != Writes::No) || held.is_some() {
                let store = state.store.read().unwrap().clone();
                let shared_at = crate::keep::people_in(&store, scope).await;
                let mut tool = remember_tool(writes, scope, shared_at);
                // A held key's notes wait for the person's approval first (`held`).
                if held.is_some() {
                    tool["description"] = json!(format!(
                        "{} What you remember here waits for the person's approval before it joins the memory:                          until they approve it, no search or advice serves it.",
                        tool["description"].as_str().unwrap_or_default()
                    ));
                }
                tools.as_array_mut().unwrap().push(tool);
            }
            // Skills compiled from the scope's documents (`crate::compile`), and their AIP graphs, those learned from
            // runs (`crate::advice`: a note is `advice/<category>/<situation>`), and those the team's admins imported
            // (`crate::skill_review::import`).
            if may_read
                && listed.offers("skills")
                && (!session
                    .documents(who, crate::compile::SKILLS, None)
                    .is_empty()
                    || !session
                        .documents(who, crate::skill_review::IMPORTED, None)
                        .is_empty()
                    || session
                        .documents(who, crate::advice::PREFIX, None)
                        .iter()
                        .any(|k| k[crate::advice::PREFIX.len()..].contains('/')))
            {
                tools.as_array_mut().unwrap().push(skills_tool());
            }
            // The entry point: a goal's AIP procedures and the advice learned from runs (`crate::advice`).
            if may_read && offers_advice(&listed) {
                tools.as_array_mut().unwrap().push(advice_tool());
            }
            if may_read {
                // The brief, once the schema's `extract` section summarises its subjects.
                if let Some(a) = crate::extract::goals::session_schema_contract(session)
                    .and_then(|c| c.aggregates)
                {
                    tools.as_array_mut().unwrap().push(brief_tool(&a.subject));
                    tools
                        .as_array_mut()
                        .unwrap()
                        .push(list_briefs_tool(&a.subject));
                }
                // Logging answers, where this memory is written (any reader may log, but a viewer, who records
                // nothing: no answers, votes or runs).
                if writes == Writes::Scope && !via.read_only {
                    tools.as_array_mut().unwrap().push(log_answer_tool());
                    tools.as_array_mut().unwrap().push(feedback_tool());
                    tools.as_array_mut().unwrap().extend(runs_tools());
                }
                if sessions {
                    tools.as_array_mut().unwrap().extend(session_tools());
                }
            }
            // An ingest key calls nothing but remember_memory.
            if may_read && may_write && writes == Writes::Scope {
                tools.as_array_mut().unwrap().push(json!({
                    "name": "forget_memory",
                    "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false},
                    "description": "Forget something you remembered (remember_memory), by the episode id it \
                        answered with: no one reads it or the facts drawn from it any more. Only its author may. \
                        Given `matching` (words of it) instead, it forgets nothing: it lists your notes that hold \
                        them, with their ids, and the facts drawn from them that hold the words. When only part of a \
                        note should go, forget that fact by its `fact_id`: search serves no one it, or the sentence it \
                        came from in what you wrote, and the rest of the note stays. With no such fact yet, forget \
                        the sentence itself: its `episode_id` and the `sentence`, as the `matching` answer lists it. \
                        Forget a whole note only when the user wants all of it gone, confirmed first.",
                    "inputSchema": {"type": "object", "properties": {
                        "episode_id": {"type": "string"},
                        "fact_id": {"type": "string", "description": "One fact of yours to forget, from a `matching` answer or search_memory"},
                        "matching": {"type": "string", "description": "Words of the note, when you don't have its id"},
                        "sentence": {"type": "string", "description": "With episode_id: the one sentence of that note to forget, as it is written there (from a `matching` answer)"},
                    }},
                }));
                tools.as_array_mut().unwrap().push(json!({
                    "name": "close_memory",
                    "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": false},
                    "description": "End a fact that stopped being true (an owner left, a decision was reversed), by \
                        the fact_id search_memory shows, with the reason as evidence. The fact keeps its history \
                        (as_of still shows it); it ends for those who may read the reason. `when` (RFC 3339 or \
                        YYYY-MM-DD) defaults to now; `acl` narrows who reads the reason to entries you hold.",
                    "inputSchema": {"type": "object", "properties": {
                        "fact_id": {"type": "string"},
                        "reason": {"type": "string", "description": "Why it stopped being true"},
                        "when": {"type": "string"},
                        "acl": {"type": "array", "items": {"type": "string"}},
                    }, "required": ["fact_id", "reason"]},
                }));
            }
            // What the caller may call, narrowed to the surface the server lists; the default one in its own
            // order, the entry point first.
            let tools = tools.as_array_mut().unwrap();
            // The browser surface also lists query_memory, whose `passages` search the page's raw-episode arm uses.
            tools.retain(|t| {
                let name = t["name"].as_str().unwrap_or_default();
                (listed.offers(name) || (browser && name == "query_memory"))
                    && (!acting || ACTING_TOOLS.contains(&name))
                    && !(hooked && matches!(name, "start_session" | "end_session"))
            });
            // The memory browser page's connector (`?surface=browser`) lists its two read tools, so a page can
            // name them; the agents' connector never does.
            if browser && may_read {
                tools.extend(browser_tools());
            }
            if listed == Listed::Default {
                tools.sort_by_key(|t| DEFAULT_TOOLS.iter().position(|n| t["name"] == *n));
                for t in tools.iter_mut().filter(|t| t["name"] == "search_memory") {
                    *t = lean_search();
                }
            }
            let store = state.store.read().unwrap().clone();
            // What memory is for, with no call order, where the scope asks (`purpose`).
            if purpose::asks(&store, scope).await {
                let shared_at = crate::keep::people_in(&store, scope).await;
                purpose::describe(tools, scope, writes == Writes::Scope, shared_at);
            }
            // Where the org gives each session a branch, the session's writes and reads name it.
            if sessions
                && let Some(org) = scope.org_name()
                && store
                    .directory()
                    .await
                    .is_ok_and(|d| d.dir.session_branches(org))
            {
                for t in tools.iter_mut().filter(|t| {
                    matches!(
                        t["name"].as_str(),
                        Some("remember_memory" | "search_memory" | "query_memory")
                    )
                }) {
                    t["inputSchema"]["properties"]["session_id"] = json!({"type": "string",
                        "description": "This conversation's session (start_session): what it remembers lands on \
                            its own branch, and it reads that branch"});
                }
            }
            ok(json!({"tools": tools}))
        }
        "tools/call" => {
            crate::phases::mark("call");
            let name = req["params"]["name"].as_str().unwrap_or_default();
            let _running = crate::running::running(format!("tool {name}"));
            // The advice and session tools carry what a person typed: masked before anything reads it.
            let said = matches!(name, "get_advice" | "start_session" | "end_session").then(|| {
                let mut a = said_redacted(req["params"]["arguments"].clone());
                // A session an agent opens without naming its client is kept under the app the call came from.
                if a.is_object()
                    && a["harness"].as_str().is_none_or(|h| h.trim().is_empty())
                    && app != "-"
                {
                    a["harness"] = json!(app);
                }
                // An agent's get_advice is read-only: the arguments that keep or record what it says are the
                // hooks' alone (`/mcp/hook`; memstore-client 0.1.15 sent them to `/mcp` as `memstore-hook`).
                if name == "get_advice"
                    && !(hook || advice_calls::from_hook(app))
                    && let Some(o) = a.as_object_mut()
                {
                    for k in advice_calls::HOOK_ONLY {
                        o.remove(k);
                    }
                }
                // When a session happened (a backfill of past sessions), and what it used, are the hook client's to
                // say: an agent's own end is dated when it ends, and says nothing of its cost.
                if name == "end_session"
                    && !(hook || advice_calls::from_hook(app))
                    && let Some(o) = a.as_object_mut()
                {
                    o.remove("occurred_at");
                    o.remove("usage");
                }
                a
            });
            let args = said.as_ref().unwrap_or(&req["params"]["arguments"]);
            let store = state.store.read().unwrap().clone();
            if acting && !ACTING_TOOLS.contains(&name) {
                eprintln!("mcp {name} refused for {}: acting for a member", who.user());
                return ok(text(
                    format!("{name} is not a tool a recorder key may call for a member"),
                    true,
                ));
            }
            // A read in a session that has its own branch reads that branch: main as it was when the session
            // first wrote, and what it wrote since.
            let on_branch;
            let (reads, session): (&Reads, &Session) = match args["session_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && matches!(name, "search_memory" | "query_memory"))
            {
                Some(sid) if may_read && session.on_main_now() => {
                    match crate::sessions::branch_of(&store, scope, who, sid, false).await {
                        Ok(Some(b)) => match store.pin(scope, &b).await {
                            Ok(s) => {
                                on_branch = Reads::alone(s);
                                (&on_branch, &on_branch)
                            }
                            Err(e) => return ok(text(format!("{e:#}"), true)),
                        },
                        _ => (reads, session),
                    }
                }
                _ => (reads, session),
            };
            if !may_read && name != "remember_memory" {
                eprintln!("mcp {name} refused for {}: an ingest key", who.user());
                return ok(text(
                    format!(
                        "{} is an ingest key: it writes memory (remember_memory), it doesn't read it",
                        who.user()
                    ),
                    true,
                ));
            }
            // What the control plane's limits stop: new memory, and asks. Search and reads never stop.
            let gate = match name {
                "remember_memory" if may_write && writes != Writes::No => Some("ingest"),
                "ask_memory" if answer_model().is_some() => Some("ask"),
                _ => None,
            };
            if let Some(why) = gate.and_then(|g| stopped_why(state, g)) {
                eprintln!("mcp {name} refused for {}: {why}", who.user());
                return ok(text(why, true));
            }
            // And the org's own limits (`crate::limits`): past its expiry nothing new is kept, and past it or its
            // month's model allowance nothing is asked.
            let limited = match gate {
                Some("ingest") => crate::limits::write_gate(scope.org_name()),
                Some(_) => crate::limits::model_gate(scope.org_name()),
                None => None,
            };
            if let Some(l) = limited {
                eprintln!("mcp {name} refused for {}: {}", who.user(), l.message);
                return ok(text(l.message, true));
            }
            let started = Instant::now();
            let _interactive = INTERACTIVE_TOOLS
                .contains(&name)
                .then(crate::priority::Interactive::begin);
            // Which tool: the slow-request line is the route's, and every tool is `/mcp`.
            crate::phases::mark(
                MCP_TOOL_MARKS
                    .iter()
                    .find(|(t, _)| *t == name)
                    .map_or("tool", |(_, m)| m),
            );
            let result = match name {
                "search_memory" => {
                    if let Some(q) = args["query"].as_str() {
                        crate::search::embed_ahead(q);
                    }
                    let _turn = state.limiter.search(&search_lane(state, who, via)).await;
                    crate::phases::mark("search turn");
                    let json_format = match args["format"].as_str() {
                        None | Some("text") => false,
                        Some("json") => true,
                        Some(f) => {
                            return ok(text(
                                format!(
                                    "format is \"text\" (the default) or \"json\", not \"{f}\""
                                ),
                                true,
                            ));
                        }
                    };
                    let k = match json_format {
                        true => args["k"].as_u64().unwrap_or(10).min(MAX_K as u64) as usize,
                        false => args["k"]
                            .as_u64()
                            .unwrap_or(cards::DEFAULT_K as u64)
                            .clamp(1, cards::MAX_RESULTS as u64)
                            as usize,
                    };
                    let query = args["query"].as_str().unwrap_or_default();
                    let page = match (&args["cursor"], &args["offset"]) {
                        (Value::String(_), _) => args["cursor"].clone(),
                        (_, Value::Number(_)) => args["offset"].clone(),
                        _ => Value::Null,
                    };
                    let explain = args["explain"].as_bool().unwrap_or(false);
                    let tags: Vec<String> = args["tags"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|t| t.as_str())
                        .map(|t| t.trim().to_lowercase())
                        .filter(|t| crate::valid_tag(t))
                        .collect();
                    // Only these predicates, or only facts about this type's entities.
                    let mut only = vec![];
                    let names = |v: &Value| -> Vec<search::Lit> {
                        match v {
                            Value::String(p) => vec![search::Lit::Str(p.clone())],
                            Value::Array(a) => a
                                .iter()
                                .filter_map(|p| p.as_str().map(|p| search::Lit::Str(p.into())))
                                .collect(),
                            _ => vec![],
                        }
                    };
                    let preds = names(&args["predicates"]);
                    if !preds.is_empty() {
                        only.push(search::Filter::In(search::Col::Predicate, preds));
                    }
                    if let Some(t) = args["type"].as_str().filter(|t| !t.is_empty()) {
                        only.push(search::of_named_type(t));
                    }
                    let (valid_at, rank_at, window) = match search_dates(args, as_of) {
                        Ok(d) => d,
                        Err(e) => return ok(text(format!("{e:#}"), true)),
                    };
                    let when = occurred_window(&window, rank_at);
                    let since = when.0;
                    let dated = !window.is_empty();
                    only.extend(window);
                    // Only facts citing an episode of these types (`slack_thread`, `sales_call`, …).
                    let kinds = match episode_kinds(&args["episode_type"]) {
                        Ok(k) => k,
                        Err(e) => return ok(text(e, true)),
                    };
                    if !kinds.is_empty() {
                        let ids = kinds
                            .iter()
                            .flat_map(|t| reads.episodes_of_type(t, who))
                            .collect();
                        only.push(search::Filter::Cites(search::Cited {
                            label: kinds.join(","),
                            ids: std::sync::Arc::new(ids),
                        }));
                    }
                    let only = (!only.is_empty()).then(|| search::Filter::and(only));
                    let order = match args["order"].as_str() {
                        None | Some("relevance") => cards::Order::Relevance,
                        Some("newest") => cards::Order::Newest,
                        Some(o) => {
                            return ok(text(
                                format!(
                                    "order is \"relevance\" (the default) or \"newest\", not \"{o}\""
                                ),
                                true,
                            ));
                        }
                    };
                    if !json_format {
                        let ask = cards::Ask {
                            query,
                            k,
                            page: &page,
                            tags: &tags,
                            only: only.as_ref(),
                            valid_at,
                            rank_at,
                            since,
                            until: when.1,
                            kinds: &kinds,
                            order,
                            max_chars: args["max_chars"]
                                .as_u64()
                                .map_or(cards::DEFAULT_CHARS, |n| n as usize)
                                .clamp(cards::MIN_CHARS, cards::MAX_CHARS),
                            dated,
                        };
                        let cards = cards::search(reads, &store, who, &ask).await;
                        crate::phases::mark("cards search");
                        cards
                    } else {
                        // The first page's source text is searched while the facts are.
                        let first = matches!(page, Value::Null);
                        // A first prompt's recall (`judge`, as the prompt hook asks it): a wider pool, judged and
                        // cut to `k` ([`crate::recall_judge`]).
                        let judge = first && args["judge"].as_bool() == Some(true);
                        // And what arrived in the window, from the episodes' rows: a dated search's first page says so.
                        let arrived = async {
                            match first && dated {
                                true => {
                                    let a = crate::arrivals::Ask {
                                        from: when.0,
                                        to: when.1,
                                        kinds: &[],
                                        types: &kinds,
                                        list: ARRIVALS_LISTED,
                                        ..Default::default()
                                    };
                                    Some(reads.arrivals(&store, who, &a).await)
                                }
                                false => None,
                            }
                        };
                        let (searched, pool, arrived) = tokio::join!(
                            facts(
                                reads,
                                &store,
                                who,
                                query,
                                k,
                                valid_at,
                                rank_at,
                                0,
                                &page,
                                explain,
                                &tags,
                                only.as_ref(),
                                judge,
                            ),
                            async {
                                match first {
                                    true => {
                                        Some(passage_pool(reads, &store, who, query, when).await)
                                    }
                                    false => None,
                                }
                            },
                            arrived
                        );
                        // Not counted, the search still answers.
                        let arrived = match arrived.transpose() {
                            Ok(a) => a.map(|(a, from)| arrived_json(reads, &a, &from, when)),
                            Err(e) => {
                                eprintln!("search_memory: arrivals: {}", writer::redacted(&e));
                                None
                            }
                        };
                        match searched {
                            Ok((hits, next, gone, missed)) => {
                                let contradicted = gone.len();
                                // A name the search asks about that nothing in memory mentions: say so, so the
                                // reader stops looking rather than reading the nearest matches as an answer.
                                // And the source text that matches from episodes no hit cites: what was said that
                                // no fact was extracted from (a Slack thread off the goal, a remembered note).
                                let found = match pool {
                                    Some(pool) => match (
                                        unmentioned(reads, &store, who, query, &hits).await,
                                        pool,
                                    ) {
                                        (Ok(m), Ok(p)) => {
                                            // A left-out claim's episodes count as cited: their text is left out too.
                                            let left: Vec<Value> = gone
                                                .iter()
                                                .map(|(_, e)| json!({"source_episodes": e}))
                                                .collect();
                                            let cited: Vec<Value> =
                                                hits.iter().cloned().chain(left).collect();
                                            Ok((
                                                m,
                                                uncited_passages(reads, query, p, &cited, &kinds),
                                            ))
                                        }
                                        (Err(e), _) | (_, Err(e)) => Err(e),
                                    },
                                    None => Ok((vec![], vec![])),
                                };
                                crate::phases::mark("unmentioned + uncited");
                                found.map(|(missing, passages)| {
                            let plain = missing.is_empty()
                                && passages.is_empty()
                                && arrived.is_none()
                                && contradicted == 0
                                && !explain;
                            let v = match (first, plain) {
                                (true, true) => json!(hits),
                                (true, false) => {
                                    let mut v = json!({"hits": hits});
                                    if explain {
                                        v["missed"] = json!(missed);
                                    }
                                    if contradicted > 0 {
                                        v["left_out_contradicted"] = json!(contradicted);
                                    }
                                    if let Some(a) = arrived {
                                        v["arrived"] = a;
                                    }
                                    if !passages.is_empty() {
                                        v["passages"] = json!(passages);
                                    }
                                    if !missing.is_empty() {
                                        v["note"] = json!(format!(
                                            "Nothing in memory mentions {} (no fact, no source text you may read): the hits share \
                                             other words only, so memory likely holds no answer about it.",
                                            missing.join(", ")));
                                    }
                                    v
                                }
                                _ => {
                                    let mut v = json!({"hits": hits, "cursor": next});
                                    if explain {
                                        v["missed"] = json!(missed);
                                    }
                                    if contradicted > 0 {
                                        v["left_out_contradicted"] = json!(contradicted);
                                    }
                                    v
                                }
                            };
                            serde_json::to_string_pretty(&v).unwrap_or_default()
                            })
                            }
                            Err(e) => Err(e),
                        }
                    }
                }
                "get_episode" => match args["document"].as_str().filter(|d| !d.is_empty()) {
                    Some(key) => document_text(reads, &store, who, key, args).await,
                    None => episode_page::get(reads, &store, who, args).await,
                },
                "query_memory" => run_query(session, &store, who, &args["query"]).await,
                // For the memory browser page (an artifact calls them by name): never in DEFAULT_TOOLS, and
                // `tools/list` doesn't offer them, so an agent in a run isn't handed a way to page the whole
                // store. Same rights as /facts/list and /advice/list.
                "list_facts" => crate::listing::facts(&store, session, who, args)
                    .await
                    .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default()),
                "list_advice" => crate::listing::advice(&store, session, who, args)
                    .await
                    .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default()),
                "get_entity" => {
                    let mut ir = json!({"id": args["id"], "include": ["evidence"]});
                    if args["type"].is_string() {
                        ir["type"] = args["type"].clone();
                    }
                    if args["select"].is_array() {
                        ir["select"] = args["select"].clone();
                    }
                    if let Some(t) = args["as_of"].as_str() {
                        ir["time"] = json!({"as_of": t});
                    }
                    run_query(session, &store, who, &ir).await
                }
                // A held key's writes wait in the held queue for the person's approval (`held`).
                "remember_memory" if let Some(app) = held => {
                    held::note(state, &store, who, via, app, args)
                        .await
                        .map(|n| match n {
                            held::Noted::Held(_, said) | held::Noted::Kept { said, .. } => said,
                        })
                }
                "start_session" if let Some(app) = held => held::start(
                    state,
                    session,
                    &store,
                    scope,
                    who,
                    via,
                    app,
                    args,
                    offers_advice(&Listed::from_env()),
                )
                .await
                .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default()),
                "end_session" if let Some(app) = held => {
                    held::end(state, &store, who, via, app, args)
                        .await
                        .map(|v| v.to_string())
                }
                // Its advice is a reader's, outside any session: nothing is routed into or kept of a held one.
                "get_advice" if held.is_some() => {
                    let mut a = args.clone();
                    if let Some(o) = a.as_object_mut() {
                        o.remove("session_id");
                        for k in advice_calls::HOOK_ONLY {
                            o.remove(k);
                        }
                    }
                    get_advice_tool(
                        state,
                        session,
                        &store,
                        scope,
                        who,
                        via,
                        Writes::No,
                        &a,
                        false,
                    )
                    .await
                }
                "remember_memory" if !may_write => {
                    Err(ToolError(reads_only_why(who, via, Some(scope))).into())
                }
                "remember_memory" if writes == Writes::Inbox => remember(state, who, args).await,
                "remember_memory" if writes == Writes::Scope => {
                    match remember_for(state, who, args) {
                        Err(e) => Err(e),
                        Ok(args) => remember_here(state, &store, scope, who, &args).await,
                    }
                }
                "forget_memory" if !may_write => {
                    Err(ToolError(reads_only_why(who, via, None)).into())
                }
                "close_memory" if !may_write => {
                    Err(ToolError(reads_only_why(who, via, None)).into())
                }
                "close_memory" if writes == Writes::Scope => close(state, &store, scope, who, args)
                    .await
                    .map(|(fact, ep)| format!("ended fact {fact}; the reason is episode {ep}")),
                "forget_memory" if writes == Writes::Scope => {
                    let eid = args["episode_id"].as_str().unwrap_or_default();
                    // One fact, not a note: ended as close_memory ends one (history kept), which the default tools
                    // don't list, so an agent asked to forget one part of a note has a way to.
                    let fact = args["fact_id"]
                        .as_str()
                        .filter(|f| eid.is_empty() && !f.trim().is_empty());
                    let matching = args["matching"]
                        .as_str()
                        .filter(|m| eid.is_empty() && !m.trim().is_empty());
                    // One sentence of a note of theirs, from it and from what quotes it, before any fact holds it.
                    let sentence = args["sentence"]
                        .as_str()
                        .filter(|t| !eid.is_empty() && !t.trim().is_empty());
                    match (fact, matching) {
                        _ if sentence.is_some() => {
                            Box::pin(forget_sentence(
                                &store,
                                scope,
                                who,
                                eid.trim(),
                                sentence.unwrap_or_default(),
                            ))
                            .await
                        }
                        (Some(f), _) => Box::pin(forget_fact(&store, scope, who, f.trim())).await,
                        // Words, not an id: the caller's own notes that hold them, forgetting nothing yet.
                        (None, Some(m)) => {
                            Box::pin(forget_matching(session, &store, scope, who, m)).await
                        }
                        (None, None) => forget(state, &store, scope, who, eid).await,
                    }
                }
                "ask_memory" if answer_model().is_some() => ask(session, &store, who, args).await,
                "skills" => skills_text(session, &store, who, args).await,
                // A viewer records and grades nothing: not even a run of theirs from before they were one.
                "record_run" | "reward_run" if via.read_only => {
                    Err(ToolError(reads_only_why(who, via, None)).into())
                }
                "record_run" if writes == Writes::Scope => {
                    record_run(state, &store, scope, who, via, args)
                        .await
                        .map(|id| json!({"run_id": id}).to_string())
                        .map_err(runs_error)
                }
                "reward_run" if writes == Writes::Scope => {
                    // A model chooses a tool's arguments: only the route says the person rated it themselves.
                    let mut args = args.clone();
                    if let Some(o) = args.as_object_mut() {
                        o.remove("by");
                    }
                    crate::runs::reward(&store, scope, who, &args)
                        .await
                        .map(|id| format!("reward recorded on run {id}"))
                        .map_err(runs_error)
                }
                "feedback_memory" if via.read_only => {
                    Err(ToolError(reads_only_why(who, via, None)).into())
                }
                "feedback_memory" if writes == Writes::Scope => crate::feedback::give(
                    &store,
                    scope,
                    who,
                    via.is_person() || state.fixed(),
                    args,
                )
                .await
                .map(|id| format!("feedback on fact {id} recorded"))
                .map_err(|e| match e.downcast_ref::<crate::feedback::Refused>() {
                    Some(r) => ToolError(r.to_string()).into(),
                    None => e,
                }),
                "log_answer" if via.read_only => {
                    Err(ToolError(reads_only_why(who, via, None)).into())
                }
                "log_answer" if writes == Writes::Scope => {
                    crate::qa_log::log(&store, scope, who, args)
                        .await
                        .map(|id| json!({"answer_id": id}).to_string())
                        .map_err(|e| match e.downcast_ref::<crate::qa_log::Refused>() {
                            Some(r) => ToolError(r.to_string()).into(),
                            None => e,
                        })
                }
                "start_session" if writes == Writes::Scope => {
                    // What the user and their team asked to be remembered is handed back with it, picked while the
                    // session opens (its advice routes meanwhile), so the start waits for the slower of the two.
                    let context = args["context"]
                        .as_str()
                        .map(str::trim)
                        .filter(|c| !c.is_empty());
                    let agent = args["max_chars"].is_null();
                    // A start refused (at the day's most, say) answers at once: the notes are not waited for.
                    let started = tokio::try_join!(
                        // Its opening ask routes to the note of the repository it runs in, when its hook said.
                        Box::pin(crate::advice_route::in_repo(
                            crate::advice_route::repo_arg(args),
                            start_session(state, session, &store, who, via, args, agent)
                        )),
                        Box::pin(async {
                            let remembered = crate::keep::for_session(session, &store, who, state.fixed())
                                .await
                                .unwrap_or_else(|e| {
                                    eprintln!(
                                        "start_session: reading what {} asked to be remembered failed: {e:#}",
                                        who.user()
                                    );
                                    Default::default()
                                });
                            // With what the user asked, only the notes that bear on it. With nothing asked yet (the
                            // hooks open a session before its first prompt), none: they would be the newest,
                            // whatever the task. The answer says how many there are, and the session's first
                            // get_advice hands the ones that bear on its task. Where the scope's agents are told
                            // what memory is for, and not to ask for advice when a task starts (`purpose`), an
                            // agent's start hands the newest that fit instead: it may never ask.
                            let notes = match context {
                                Some(c) => {
                                    let judge = crate::keep::judges(&store, scope).await;
                                    (crate::keep::bearing_on(c, remembered, judge).await, None)
                                }
                                None if agent && purpose::asks(&store, scope).await => {
                                    (crate::keep::newest(remembered), None)
                                }
                                None => (
                                    Default::default(),
                                    Some((remembered.0.len(), remembered.1.len())),
                                ),
                            };
                            crate::phases::mark("notes: picked");
                            Ok::<_, anyhow::Error>(notes)
                        }),
                    );
                    let started = started
                        .map(|((l, served), (remembered, later))| {
                            // What the person opened with, in their words: the preferences in it are kept.
                            if args["keep"].as_bool() != Some(false) {
                                let said = args["context"].as_str().unwrap_or_default();
                                crate::sessions::keep_later(
                                    &store,
                                    scope,
                                    &l,
                                    &provenance(who, ""),
                                    said,
                                    false,
                                );
                            }
                            crate::sessions::notes_at_start(
                                scope,
                                who,
                                &l.answer_id,
                                later.is_some_and(|(m, t)| m + t > 0),
                            );
                            note_recalled(
                                &store,
                                session,
                                who,
                                &l.answer_id,
                                "start",
                                &remembered.0,
                            );
                            let out = session_started(
                                &l,
                                &served,
                                session.vis().episode_type_counts(who),
                            );
                            crate::phases::mark("answer built");
                            (
                                l.answer_id.clone(),
                                crate::keep::with_remembered(out, remembered, later),
                            )
                        })
                        .map_err(runs_error);
                    // What the person did lately, after the start: the log is read (cached) once the session is in it.
                    match started {
                        Ok((id, out)) => {
                            // The scripts its task's API has (`crate::advice_scripts`), after the rest.
                            let scripts = match context {
                                Some(c) => {
                                    crate::advice_scripts::served(
                                        session,
                                        &store,
                                        who,
                                        c,
                                        None,
                                        Some(&id),
                                    )
                                    .await
                                }
                                None => vec![],
                            };
                            let out = match serde_json::from_str::<Value>(&out) {
                                Ok(v) if !scripts.is_empty() => with_leads(
                                    v,
                                    &Addenda {
                                        scripts,
                                        ..Default::default()
                                    },
                                    args["max_chars"].as_u64(),
                                )
                                .to_string(),
                                _ => out,
                            };
                            Ok(crate::sessions::with_recent(
                                out,
                                crate::sessions::recent(&store, scope, who.user(), &id).await,
                            ))
                        }
                        Err(e) => Err(e),
                    }
                }
                "end_session" if !may_write => {
                    Err(ToolError(reads_only_why(who, via, None)).into())
                }
                "end_session" if writes == Writes::Scope => {
                    end_session(state, &store, scope, who, via, args)
                        .await
                        .map(|v| v.to_string())
                        .map_err(runs_error)
                }
                "get_advice" => {
                    // Routed to the note of the repository the session runs in, when its hook said.
                    Box::pin(crate::advice_route::in_repo(
                        crate::advice_route::repo_arg(args),
                        get_advice_tool(
                            state, session, &store, scope, who, via, writes, args, hook,
                        ),
                    ))
                    .await
                }
                "list_briefs" => list_briefs(session, &store, who, args)
                    .await
                    .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default()),
                "get_brief" => {
                    let subject = args["subject"].as_str().unwrap_or_default();
                    let since = crate::brief::Since::parse(args["since"].as_str());
                    if !subject.contains(':') {
                        Err(ToolError("subject is an id such as deal:hs-1234567890".into()).into())
                    } else if let Err(e) = since {
                        Err(ToolError(e).into())
                    } else {
                        let since = since.unwrap_or(crate::brief::Since::Recent);
                        let refreshed = match episode_page::flag_arg(args, "refresh") {
                            true => Some(refresh_brief(session, &store, who, subject).await),
                            false => None,
                        };
                        // What the refresh wrote: the session was pinned before it (if it can't be pinned
                        // again, the brief is served as of before).
                        let fresh = match &refreshed {
                            Some(_) if session.on_main_now() => {
                                store.pin(session.scope(), MAIN).await.ok()
                            }
                            _ => None,
                        };
                        crate::brief::brief_since(
                            fresh.as_ref().unwrap_or(session),
                            &store,
                            who,
                            subject,
                            since,
                        )
                        .await
                        .map(|mut v| {
                            if let Some(r) = refreshed {
                                v["refresh"] = json!(r);
                            }
                            serde_json::to_string_pretty(&v).unwrap_or_default()
                        })
                    }
                }
                _ => return err(-32602, "unknown tool"),
            };
            // Every tool is one route (`/mcp`): which one was slow is only here.
            crate::phases::mark("tool done");
            let took = started.elapsed();
            if took >= slow_after() {
                eprintln!("slow mcp tool: {name} in {} ms", took.as_millis());
            }
            if matches!(name, "start_session" | "get_advice") {
                let answer = result.as_deref().map_err(|_| ());
                let session = match name {
                    "start_session" => answer
                        .ok()
                        .and_then(|t| serde_json::from_str::<Value>(t).ok())
                        .and_then(|v| v["session_id"].as_str().map(String::from)),
                    _ => args["session_id"]
                        .as_str()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .or_else(|| answer.ok().and_then(advice_calls::session_named)),
                };
                let moment = match name {
                    "start_session" => "start",
                    _ if !args["event"].is_null() => "event",
                    _ => args["moment"].as_str().unwrap_or("agent"),
                };
                advice_calls::log(
                    scope.org_name(),
                    who.user(),
                    app,
                    &format!("mcp:{name}"),
                    session.as_deref(),
                    moment,
                    advice_calls::outcome(answer),
                    took,
                );
            }
            if result.is_ok() {
                use crate::usage::Op;
                let op = match name {
                    "search_memory" | "query_memory" => Some(Op::Search),
                    "get_episode" | "get_entity" => Some(Op::Read),
                    "remember_memory" => Some(Op::Turn),
                    "ask_memory" => Some(Op::Ask { byok: state.byok }),
                    _ => None,
                };
                if let Some(op) = op {
                    crate::usage::METER.op(op, who.user());
                }
            }
            match result {
                Ok(t) => ok(text(t, false)),
                // A session's end refused for now: the tool's own error, saying when to send it again, as a start past
                // the day's most does (`capped_start`), but no `daily_cap`: the hooks keep the end to send again.
                Err(e) if e.downcast_ref::<crate::sessions::EndBusy>().is_some() => {
                    let busy = e.downcast_ref::<crate::sessions::EndBusy>().expect("busy");
                    let mut answer = text(busy.why.clone(), true);
                    answer["_meta"] = json!({"retry_after_secs": busy.retry_after_secs});
                    ok(answer)
                }
                Err(e) => {
                    eprintln!("mcp tool failed: {e:#}");
                    // Only messages written for the caller (bad arguments) are shown; the rest stay in the log.
                    let msg = match (
                        e.downcast_ref::<ToolError>(),
                        e.downcast_ref::<crate::workspace::CapReached>(),
                        crate::limits::LimitReached::of(&e),
                    ) {
                        (Some(m), _, _) => m.0.clone(),
                        (None, Some(c), _) => c.0.clone(),
                        (None, None, Some(l)) => l.message.clone(),
                        (None, None, None) => "tool failed".into(),
                    };
                    ok(text(msg, true))
                }
            }
        }
        _ => err(-32601, "method not found"),
    }
}

/// A query's answer as pretty JSON; a mistake in the query is shown to the caller.
async fn run_query(
    session: &Session,
    store: &Store,
    who: &Principal,
    ir: &Value,
) -> Result<String> {
    match query::run_json(store, session, who, ir).await {
        Ok(v) => Ok(serde_json::to_string_pretty(&v).unwrap_or_default()),
        Err(e) => match e.downcast_ref::<query::QueryError>() {
            Some(q) => Err(ToolError(q.0.clone()).into()),
            None => Err(e),
        },
    }
}

/// A tool failure the caller should see (bad arguments), as opposed to an internal error.
#[derive(Debug)]
struct ToolError(String);
impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ToolError {}

/// `AMPUP_MEMORY_WHOAMI_FUNCTION`: `project.dataset.function`, a BigQuery remote function (one STRING argument) on
/// this service's `/whoami`.
fn whoami_function() -> Option<String> {
    std::env::var("AMPUP_MEMORY_WHOAMI_FUNCTION")
        .ok()
        .filter(|t| {
            !t.is_empty()
                && t.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        })
}

/// `AMPUP_MEMORY_INBOX_TABLE` (GCP: `project.dataset.table` of the BigQuery inbox) turns on `remember_memory`.
fn inbox_table() -> Option<String> {
    std::env::var("AMPUP_MEMORY_INBOX_TABLE").ok().filter(|t| {
        !t.is_empty()
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    })
}

/// `AMPUP_MEMORY_ANSWER_MODEL` (GCP: a Gemini model on Vertex AI) turns on `ask_memory`.
fn answer_model() -> Option<String> {
    std::env::var("AMPUP_MEMORY_ANSWER_MODEL").ok().filter(|m| {
        !m.is_empty()
            && m.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    })
}

/// How to write a query, for the `query_memory` description. The engine names no domain: the
/// `@...@` slots are filled from the scope's schema by [`query_guide`], and its types follow.
const QUERY_GUIDE: &str = "Query the memory with filters over typed entities. A query is a JSON object: \
find (entities | facts | count | changes | passages | schema; default entities), type (an entity type below), \
id (an id or list), match ({\"name\": text}: resolve a name or alias), where (a list of clauses that \
all hold: {\"attr\": a, op: value} with op one of eq ne in gt gte lt lte between exists missing \
contains older_than within (durations like \"14d\"); {\"rel\": a, \"to\": query} follows a \
reference; {\"rel_from\": a, \"from\": query} finds what another entity points at; {\"any\": [...]}; \
{\"not\": clause}), time (\"now\" default, \"all\", {\"as_of\": date}, {\"between\": [from, to]}: what held at some point in it, \
{\"during\": [from, to]}: what was first stated in it, as a call's mentions in a quarter), \
text (rank by keyword and meaning), select (attributes; \"@PATH@\" follows a reference), \
group_by (an attribute, a dotted path like \"@PATH@\", or a list of them) and metrics \
([\"count\", {\"sum\": attr}]) for find count. Prefer a named metric listed below when one fits: {\"metric\": name}, \
optionally with extra where clauses, time, group_by, limit or include; find metrics answers every named metric \
(only those with one of tags, when given) at once, by tag. order (\"relevance\", \"time\", \
\"id\" or [{\"by\": attr, \"dir\": \"desc\"}]), include ([\"evidence\"]: source episodes and quotes; on a count, \
each group's members, up to limit, with the facts that put them there), \
limit (at most 500; a result with more returns a cursor: send the same query with \"cursor\" for the next page). find passages searches source text (messages, notes, documents, transcripts): text ranks by keyword and \
meaning; about (an id, ids, or a query) keeps sources about those entities or their parts, up to two \
hops@PARTS@; evidence filters by source and time ({\"source\": [\"email\"], \"occurred\": \
{\"gte\": date}}). Each hit is a short snippet with an id, title, source, date and about: read the whole \
text of the hits that matter with {\"find\": \"passages\", \"id\": [ids]} (up to 10 at a time). Hits come 20 \
at a time. group_by a type@GROUP@ turns hits into one row \
per entity with how many hits it has and its best one: use it for which or how many of them mention \
something. Known aliases of a name are searched too (\"variants\" lists them); transcripts misspell names, \
so try other spellings when a name finds little. An empty result means nothing you can see matches, not \
that it doesn't exist. Under now and as_of, a newer value of a one-valued attribute replaces the older one, and a value \
can also end with no replacement (it is then absent under now; find changes reports it as \"ended\", and \
as_of an earlier date shows it with its valid_to). find changes takes time {\"between\": [from, to]} (a date as to includes that whole day) or \"all\". \
Text searches rank newer sources and facts a little higher as of the query's time (recency: false ranks by match \
alone), and a page of passages spreads over kinds of source (diverse: false keeps pure rank order). A passage answer \
says newest_source (when the newest source you may see occurred, by the answer's as_of): memory reaches no further. \
Which to use: records, their history, relations and counts come from entities, facts, count and changes; what \
someone said or wrote (opinions, promises, concerns, exact wording) comes from find passages. A question \
about a named entity often needs both: find the record, then passages about it. Example: @EXAMPLE@.";

/// [`QUERY_GUIDE`] with its examples drawn from `schema`, so each scope sees its own types.
fn query_guide(schema: Option<&crate::query::schema::Schema>) -> String {
    let path = schema
        .and_then(|s| s.reference_path())
        .unwrap_or_else(|| "<reference>.name".into());
    let wholes = schema.map(|s| s.wholes()).unwrap_or_default();
    // One part of the biggest whole, preferring a part that is itself a whole (both hops).
    let parts = wholes.first().map_or(String::new(), |(whole, parts)| {
        let part = parts
            .iter()
            .find(|p| wholes.iter().any(|(w, _)| w == *p))
            .unwrap_or(&parts[0]);
        format!(" (here {} {part} is part of its {whole})", article(part))
    });
    let mut group: Vec<&str> = wholes.iter().take(2).map(|(w, _)| w.as_str()).collect();
    if group.is_empty() {
        group = schema.map_or(vec![], |s| {
            s.types.keys().take(2).map(String::as_str).collect()
        });
    }
    let group = if group.is_empty() {
        String::new()
    } else {
        let quoted: Vec<String> = group.iter().map(|t| format!("\"{t}\"")).collect();
        format!(" ({})", quoted.join(", "))
    };
    let example = schema
        .and_then(|s| s.example_query())
        .unwrap_or_else(|| json!({"where": [{"attr": "<attribute>", "eq": "<value>"}]}));
    QUERY_GUIDE
        .replace("@PATH@", &path)
        .replace("@PARTS@", &parts)
        .replace("@GROUP@", &group)
        .replace("@EXAMPLE@", &example.to_string())
}

fn article(word: &str) -> &'static str {
    if word.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    }
}

/// The MCP tools listed by default: a conversation is a session (`start_session` ... `end_session`, whose
/// transcript teaches the next one), each task in it starts with the procedure and lessons for it (`get_advice`),
/// and between them an agent looks up facts and their sources and remembers what it learns. Six tools leave an
/// agent little to choose wrongly among; `record_run` stays callable for harnesses that record runs themselves.
/// Where the schema summarises its subjects, `get_brief` and `list_briefs` too: a deal's standing in one read. And
/// `feedback_memory`, where the memory is written: whether a skill or a fact helped, which grades it.
const DEFAULT_TOOLS: [&str; 10] = [
    "start_session",
    "get_advice",
    "end_session",
    "search_memory",
    "get_episode",
    "remember_memory",
    "forget_memory",
    "get_brief",
    "list_briefs",
    "feedback_memory",
];

/// The routes a Studio page reads, and advice and search over HTTP: interactive reads, which background loops step
/// aside for while they run ([`crate::priority`]). An MCP call is one when its tool is in [`INTERACTIVE_TOOLS`].
const INTERACTIVE_ROUTES: [&str; 12] = [
    "/browse",
    "/admin",
    "/me",
    "/facts/list",
    "/advice/list",
    "/lessons",
    "/advice-traces",
    "/brief",
    "/transcripts",
    "/advice",
    "/search",
    "/episode",
];

/// The MCP tools whose calls are interactive reads (a hook's `get_advice` among them): an agent waits for each.
const INTERACTIVE_TOOLS: [&str; 2] = ["get_advice", "search_memory"];

/// The mark each tool's call sets in a slow request's steps (`crate::phases`, which takes static names).
const MCP_TOOL_MARKS: [(&str, &str); 20] = [
    ("search_memory", "tool search_memory"),
    ("get_episode", "tool get_episode"),
    ("query_memory", "tool query_memory"),
    ("list_facts", "tool list_facts"),
    ("list_advice", "tool list_advice"),
    ("get_entity", "tool get_entity"),
    ("remember_memory", "tool remember_memory"),
    ("forget_memory", "tool forget_memory"),
    ("close_memory", "tool close_memory"),
    ("ask_memory", "tool ask_memory"),
    ("skills", "tool skills"),
    ("record_run", "tool record_run"),
    ("reward_run", "tool reward_run"),
    ("feedback_memory", "tool feedback_memory"),
    ("log_answer", "tool log_answer"),
    ("start_session", "tool start_session"),
    ("end_session", "tool end_session"),
    ("get_advice", "tool get_advice"),
    ("list_briefs", "tool list_briefs"),
    ("get_brief", "tool get_brief"),
];

/// What a recorder key may call over `/mcp` for the member it names in `x-memstore-as`: the session loop,
/// advice and reading, never writing or forgetting memory as them.
const ACTING_TOOLS: [&str; 4] = [
    "start_session",
    "end_session",
    "get_advice",
    "search_memory",
];

/// `search_memory` as the default surface lists it: the query, how many, a period and the next page. Its other
/// arguments (`as_of`, `format`, `predicates`, `episode_type` and the rest) still work by name, and
/// `AMPUP_MEMORY_MCP_TOOLS=all` lists them; few agents need them, and every turn pays for what is listed.
fn lean_search() -> Value {
    json!({
        "name": "search_memory",
        "annotations": {"readOnlyHint": true, "openWorldHint": false},
        "description": "Search the team memory: facts extracted from the organization's conversations, documents \
            and systems, with their source text. One numbered result per entity: its id and name, when, the \
            facts about it, and pointers such as [e1 t192] (episode e1, its turn 192; get_episode reads it). \
            For what was said or happened in a period, pass start_date and end_date: the answer then also \
            says what arrived in it by kind of source, whatever the query's words, and which items have no \
            facts yet. When the query names something nothing in memory mentions, the answer says so. A \
            cursor at the end reads the next page.",
        "inputSchema": {"type": "object", "properties": {
            "query": {"type": "string", "description": "Words to search for"},
            "k": {"type": "integer", "description": "How many results (default 10, at most 50)"},
            "start_date": {"type": "string", "description": "A date or time: only facts first stated on or after it"},
            "end_date": {"type": "string", "description": "A date (the whole day) or time: only facts first stated on or before it"},
            "cursor": {"type": "string", "description": "The cursor a previous page returned: the next page"},
        }, "required": ["query"]},
    })
}

/// Which tools `tools/list` offers, as `AMPUP_MEMORY_MCP_TOOLS` says.
#[derive(PartialEq)]
enum Listed {
    /// Unset: [`DEFAULT_TOOLS`].
    Default,
    /// `all`: every tool the caller may call.
    All,
    /// Comma-separated names: those alone.
    Named(Vec<String>),
}

impl Listed {
    /// Read on each call, as the other tool switches are (`AMPUP_MEMORY_ANSWER_MODEL`).
    fn from_env() -> Self {
        match std::env::var("AMPUP_MEMORY_MCP_TOOLS") {
            Ok(v) if v.trim().eq_ignore_ascii_case("all") => Listed::All,
            Ok(v) if !v.trim().is_empty() => Listed::Named(
                v.split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect(),
            ),
            _ => Listed::Default,
        }
    }

    /// Whether `tools/list` offers `name`, before the caller's permissions, which still apply (a reader key isn't
    /// offered remember_memory, whatever is named). Listing picks the surface, never the rights: `tools/call`
    /// runs a tool the caller may call by name, listed or not, since benchmark arms and older clients call them.
    fn offers(&self, name: &str) -> bool {
        match self {
            Listed::Default => DEFAULT_TOOLS.contains(&name),
            Listed::All => true,
            Listed::Named(names) => names.iter().any(|n| n == name),
        }
    }
}

/// `list_facts` and `list_advice`, for the memory browser page: what `/facts/list` and `/advice/list` answer,
/// as the signed-in caller. Listed only on `/mcp?surface=browser`.
fn browser_tools() -> Vec<Value> {
    let window = |what: &str| json!({"type": "object", "description": format!("{what}: gte, gt, lte, lt, each a date (YYYY-MM-DD), an RFC 3339 time or microseconds")});
    let strings = |what: &str| json!({"description": what, "oneOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]});
    vec![
        json!({
            "name": "list_facts",
            "description": "List the facts you may read, newest first, narrowed by any of the filters; pages with `cursor`. \
                For a browser page: an agent searches with search_memory instead.",
            "inputSchema": {"type": "object", "properties": {
                "text": {"type": "string", "description": "Case-insensitive substring of the value or its quote"},
                "entity": strings("An entity id, or a list of them"),
                "entity_type": strings("Entity type, or a list of them"),
                "predicate": strings("Predicate, or a list of them"),
                "source": strings("Source prefixes: the fact cites an episode whose source starts with one (mcp:remember_memory:, slack:, ampup:meeting:)"),
                "tags": strings("Facts carrying any of these tags"),
                "status": {"type": "string", "enum": ["open", "ended", "any"]},
                "valid_from": window("Window on when the fact became true"),
                "order": {"type": "string", "enum": ["newest", "oldest"]},
                "limit": {"type": "integer", "description": "At most 500; default 50"},
                "cursor": {"type": "string", "description": "From the previous page"},
            }},
            "annotations": {"readOnlyHint": true},
        }),
        json!({
            "name": "list_advice",
            "description": "List the advice you may read: your own and the team's, narrowed by any of the filters; pages with \
                `cursor`. For a browser page: an agent gets advice with get_advice instead.",
            "inputSchema": {"type": "object", "properties": {
                "space": {"type": "string", "enum": ["mine", "team", "all"]},
                "category": strings("Category, or a list of them"),
                "situation": strings("Situation, or a list of them"),
                "text": {"type": "string", "description": "Substring of the situation's `when` or its note"},
                "ratified": {"type": "boolean", "description": "Ratified: by an admin, or backed by outcomes or people's responses and past the evidence bar (reported only: every note is served either way)"},
                "min_helped": {"type": "integer"},
                "min_served": {"type": "integer"},
                "learned": window("Window on when the note was written"),
                "include": {"type": "string", "enum": ["text"], "description": "text: each entry carries its note"},
                "limit": {"type": "integer", "description": "At most 200; default 50"},
                "cursor": {"type": "string", "description": "From the previous page"},
            }},
            "annotations": {"readOnlyHint": true},
        }),
    ]
}

/// Whether a reader is offered `get_advice`. It needs no advice learned yet, since it serves a goal's AIP
/// procedures before any run is rewarded, only a model to route the task with; with none it can't answer, so
/// it's listed then only where `AMPUP_MEMORY_MCP_TOOLS` names it.
fn offers_advice(listed: &Listed) -> bool {
    match listed {
        Listed::Named(_) => listed.offers("get_advice"),
        _ => {
            listed.offers("get_advice")
                && matches!(crate::extract::Extractor::route_from_env(), Ok(Some(_)))
        }
    }
}

/// The MCP instructions with the default tools, after the session lifecycle where sessions are kept
/// (`sessions`). Without sessions (a read-only view), `advice` says whether `get_advice` is still offered.
fn loop_instructions(advice: bool, sessions: bool) -> String {
    let first = if advice && !sessions {
        "Start each task with get_advice, once, with the task and any instructions that came with it. "
    } else {
        ""
    };
    // When to read, for every client: a skill or a rule the host may never load says it again. What to write
    // leads the session instructions ([`lifecycle_instructions`]), where the memory is written.
    format!(
        "{first}Read memory before guessing at what the team decided, said or prefers: search_memory for facts \
         from the organization's conversations, documents and systems, get_episode for the source text a fact \
         cites, and, where get_brief is offered, a subject's brief first when asked where it stands."
    )
}

fn tools(schema: Option<&crate::query::schema::Schema>) -> Value {
    let types = match schema {
        Some(s) => format!("\n\nThis memory's {}", s.summary()),
        None => {
            "\n\nThis memory has no schema: leave out type; attributes are untyped text.".into()
        }
    };
    let mut tools = vec![
        json!({
                "name": "query_memory",
                "annotations": {"readOnlyHint": true, "openWorldHint": false},
                "description": format!("{}{types}", query_guide(schema)),
                "inputSchema": {"type": "object", "properties": {
                    "query": {"type": "object", "description": "The query (see above)"},
                }, "required": ["query"]},
        }),
        json!({
                "name": "get_entity",
                "annotations": {"readOnlyHint": true, "openWorldHint": false},
                "description": "Everything the memory holds about one entity, by id (<type>:<key>, as query results give it, \
                    or the key with its type): its current values, each with the source episodes and quote it came from. \
                    Use query_memory to find ids by filters or by name.",
                "inputSchema": {"type": "object", "properties": {
                    "id": {"type": "string"},
                    "type": {"type": "string", "description": "The entity's type, when id is only its key (a CRM's own id)"},
                    "select": {"type": "array", "items": {"type": "string"}, "description": "Only these attributes"},
                    "as_of": {"type": "string", "description": "A date: the values as they were then"},
                }, "required": ["id"]},
        }),
        json!({
                "name": "search_memory",
                "annotations": {"readOnlyHint": true, "openWorldHint": false},
                "description": "Search the team memory: facts extracted from the organization's conversations, \
                    documents and systems, and their source text. The answer is compact text with one numbered \
                    result per entity (an item a conversation opens, such as a commitment, shows on one line \
                    under the entity its conversation is the record of): its id and name, when, the title of the \
                    episode it comes from, the facts found about it and then its other current facts (people \
                    and ids named, quotes, and a pointer such as [e1 t192]: episode e1, its turn 192), and the \
                    line of its source that best matches the query. Entity types the query names (\"meetings \
                    with Acme\") come first; then the best matches, newer facts ranking a little higher as of \
                    the search's date (as_of; else now). Asking about an earlier time? Pass as_of: the memory as \
                    it stood on that date, with the values that held then. For what was said or happened in a \
                    period, pass start_date and end_date: the answer then also says what arrived in the period, \
                    counted from what was ingested whatever the query's words (per kind of source, how many and \
                    the latest), and lists the newest items no fact has been extracted from yet, which a search \
                    finds only by their words. A fact claiming something didn't happen (no new tickets since \
                    nine, a feed stalled) is checked against what memory received since: contradicted, it is \
                    left out and the answer says how many (as_of shows it, marked); else it says so, and one \
                    nothing can check goes stale within a day. Facts that share no word with the query are left out \
                    when others do, and the answer says how many; when none does, it says the results are only \
                    nearest in meaning. Source text that matches in episodes no result cites follows the \
                    results; then the full ids of the episodes cited (get_episode reads one), and a cursor when \
                    there are more results. When the query names something (a product, a code like AI-VeriSim \
                    or 5G) that nothing in memory mentions, the answer says so: memory holds no answer about \
                    it. format \"json\" returns the matching facts one by one instead, with fact ids, scores and \
                    full citations (and {hits, note} when the query names something nothing mentions; each fact names its \
                    episode_type, and the first page adds `passages`: matching source text from episodes no hit cites, \
                    and with dates `arrived`: {from, to, episodes, by_kind, unread, unread_episodes}; \
                    `left_out_contradicted` counts claims of absence left out). \
                    Every fact comes from an episode of a type (sales_call, slack_thread, email, crm_update, incident, doc): \
                    episode_type narrows the search to one or more, and start_session says how many of each this \
                    memory holds (memory_holds).",
                "inputSchema": {"type": "object", "properties": {
                    "query": {"type": "string", "description": "Words to search for"},
                    "predicates": {"type": "array", "items": {"type": "string"}, "description": "Only facts with these predicates (the schema in query_memory lists them)"},
                    "type": {"type": "string", "description": "Only facts about entities of this type (as the schema types them, or as their id starts: deal for deal:…)"},
                    "k": {"type": "integer", "description": "How many results (default 10, at most 50); with format \"json\", how many facts (default 10, at most 500)"},
                    "order": {"type": "string", "enum": ["relevance", "newest"], "description": "Results best match first (default), or newest first"},
                    "max_chars": {"type": "integer", "description": "How long the answer may be, in characters (default 8000, 1000 to 60000): results past it come on the next page"},
                    "format": {"type": "string", "enum": ["text", "json"], "description": "text (default): results as described above. json: the matching facts one by one, with entity, predicate, value, valid_from (microseconds since epoch), fact_id, the ids of the episodes each cites, score and written_by (extract:<model>, or posted by an agent, a script or an import)"},
                    "offset": {"type": "integer", "description": "Skip this many of the best results (a later page)"},
                    "cursor": {"type": "string", "description": "The cursor a previous page returned: the next page, of the memory as that first page read it"},
                    "explain": {"type": "boolean", "description": "With format \"json\": also say why each fact ranked where it did (its rank, the keyword and meaning signals and each one's part of the score, origin and time scales), and list the best of the facts found but not returned, with why (`missed`)"},
                    "tags": {"type": "array", "items": {"type": "string"}, "description": "Only facts carrying every one of these tags"},
                    "as_of": {"type": "string", "description": "A date (YYYY-MM-DD, the whole day) or RFC 3339 time: search the memory as it stood then (the values that held then, newer facts ranking higher as of then). Default: now, or the connection's as_of"},
                    "start_date": {"type": "string", "description": "A date or time: only facts first stated on or after it"},
                    "end_date": {"type": "string", "description": "A date (the whole day) or time: only facts first stated on or before it"},
                    "episode_type": {"type": ["string", "array"], "items": {"type": "string"}, "description": "Only facts (and passages) from episodes of this type or these types (sales_call, email, slack_thread, crm_update, incident, doc); start_session says how many of each this memory holds"},
                }, "required": ["query"]},
        }),
        json!({
                "name": "get_episode",
                "annotations": {"readOnlyHint": true, "openWorldHint": false},
                "description": "The source text of an episode (a Slack thread, PR, call, doc) by \
                    its id (search_memory's Sources list, or a fact's source_episodes). A short one comes \
                    back whole. A long one \
                    (over 12 KB, such as a long call) comes back in pages of its numbered units (a \
                    call's turns, a thread's messages, an email's or doc's paragraphs): the first page \
                    and a next_offset to read on from. Read a part with offset/limit, or the units \
                    around the one a fact cites (cite.turn, cite.paragraph, a message's ts; the 3 of \
                    a search result's [e1 t3], p3 or m<ts>) with \
                    around/window; whole: true returns all of it. episode_id may also be a fact's \
                    subject (a result's `rule:offer_revival`) or a fact's id: the episodes its facts \
                    cite, newest first (the newest few, then the others' ids; with a part asked for, \
                    the newest one, in that part). Or, with `document`, a document kept in versions, by its key: the \
                    newest version, or the one current on `as_of`. A key ending in \"/\" lists the \
                    documents under it.",
                "inputSchema": {"type": "object", "properties": {
                    "episode_id": {"type": "string", "description": "An episode's id, or a fact's subject (type:name) or id"},
                    "offset": {"type": "integer", "description": "With episode_id: the first unit to return (units are numbered from 0; a page's next_offset)"},
                    "limit": {"type": "integer", "description": "With episode_id: how many units (at most 200; default as many as fit in about 12 KB)"},
                    "around": {"type": "string", "description": "With episode_id: the unit to centre on: its number (a fact's cite.turn or cite.paragraph, such as \"42\"; a JSON number works too), a Slack message's ts, or the pointer a search result shows after the episode (\"t192\", \"p3\", \"@656\")"},
                    "window": {"type": "integer", "description": "With around: units on each side (default 5)"},
                    "whole": {"type": "boolean", "description": "With episode_id: the whole body, however long"},
                    "document": {"type": "string", "description": "A document's key, instead of an episode id (a fact's subject or id works here too)"},
                    "as_of": {"type": "string", "description": "With document: a date or time; the version current then"},
                }},
        }),
    ];
    if answer_model().is_some() {
        tools.push(json!({
            "name": "ask_memory",
            "annotations": {"readOnlyHint": true, "openWorldHint": false},
            "description": "Answer a question from the team memory: the best-matching facts plus excerpts of the \
                episodes they cite, answered by Gemini with [episode <id>] citations. Says \"unknown\" when the \
                memory doesn't cover it.",
            "inputSchema": {"type": "object", "properties": {
                "question": {"type": "string"},
                "use_sources": {"type": "boolean", "description": "Read cited episode excerpts too (default true)"},
            }, "required": ["question"]},
        }));
    }
    json!(tools)
}

/// The `skills` tool, offered when the scope has compiled skills or a note was learned from runs.
fn skills_tool() -> Value {
    json!({
        "name": "skills",
        "annotations": {"readOnlyHint": true, "openWorldHint": false},
        "description": "Skills this memory has: those learned from this organization's past runs (what got the \
            right outcome in a kind of task, and the pitfalls of the runs that didn't), and those compiled from its \
            documents (numbered steps with the exact tools, values and checks, and an AIP step graph for each), \
            and the SKILL.md files the team's admins imported. With no arguments: the learned skills, each with \
            when it applies, the imported ones, then the compiled skills' routing index. With skill: that skill \
            in full, a learned one (`<category>/<situation>`) with where it came from, an imported one \
            (`imported:<name>`) as a SKILL.md, a compiled one (its slug) with its AIP graph.",
        "inputSchema": {"type": "object", "properties": {
            "skill": {"type": "string", "description": "A skill's key, from the list"},
        }},
    })
}

/// The `skills` tool: the learned skills and the routing indexes the caller may read, or one skill (a learned one
/// with where it came from, or a compiled one with its AIP graph). A `goal`, from before skills were compiled per
/// scope, is ignored.
async fn skills_text(
    session: &Session,
    store: &Store,
    who: &Principal,
    args: &Value,
) -> Result<String> {
    let skill = args["skill"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // A learned skill's key is `<category>/<situation>`; a compiled one's is its slug (`skill:<slug>` as an answer
    // names it).
    if let Some(k) = skill.filter(|k| k.contains('/')) {
        let Some((s, note)) = crate::advice::learned_one(session, store, who, k).await? else {
            return Err(
                ToolError(format!("no skill {k} learned from runs that you may read")).into(),
            );
        };
        return Ok(format!("{}\n\n{}", s.line(), note.trim()));
    }
    // An imported skill: `imported:<name>`, or its bare name where no compiled skill goes by it.
    let imported = |name: &str| {
        let key = format!("{}{name}", crate::skill_review::IMPORTED);
        async move {
            anyhow::Ok(
                match session.document(store, who, &key, None).await? {
                    Some((id, at, body)) => {
                        crate::skill_review::Skill::of_document(&key, id, at, &body)
                    }
                    None => None,
                }
                .map(|s| crate::skill_review::as_loaded(&s)),
            )
        }
    };
    if let Some(name) = skill.and_then(|k| k.strip_prefix("imported:")) {
        return imported(name.trim()).await?.ok_or_else(|| {
            ToolError(format!("no imported skill {name} that you may read")).into()
        });
    }
    if let Some(k) = skill {
        let slug = k.strip_prefix("skill:").unwrap_or(k);
        let body = session
            .document(store, who, &crate::compile::skill_key(slug), None)
            .await?
            .filter(|_| !crate::compile::is_index(&crate::compile::skill_key(slug)));
        let Some((_, _, body)) = body else {
            if !k.starts_with("skill:")
                && let Some(text) = imported(slug).await?
            {
                return Ok(text);
            }
            return Err(ToolError(format!("no skill {k} that you may read")).into());
        };
        let text = String::from_utf8_lossy(&body);
        let text = text.split_once("-->\n").map_or(text.as_ref(), |(_, t)| t);
        let graph = session
            .document(store, who, &crate::compile::aip_key(slug), None)
            .await?
            .map(|(_, _, b)| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_else(|| "(no AIP graph yet)".into());
        return Ok(format!("{text}\n## AIP step graph\n\n{graph}"));
    }
    let mut out = vec![];
    let learned = crate::advice::learned(session, store, who).await?;
    if !learned.is_empty() {
        let lines: Vec<String> = learned
            .iter()
            .map(|(s, when)| {
                format!(
                    "- `{}`: {when} (version {}, {})",
                    s.key,
                    s.version,
                    s.provenance()
                )
            })
            .collect();
        out.push(format!(
            "# Skills learned from runs\n\nOne line per kind of task this memory learned from past runs, by its \
             key (pass it as skill to read it), with when it applies.\n\n{}\n",
            lines.join("\n")
        ));
    }
    let imported = crate::skill_review::imported(session, store, who).await?;
    if !imported.is_empty() {
        let lines: Vec<String> = imported
            .iter()
            .map(|s| {
                format!(
                    "- `imported:{}`: {}",
                    s.name,
                    s.description.as_deref().unwrap_or("(no description)")
                )
            })
            .collect();
        out.push(format!(
            "# Skills the team imported

SKILL.md files the team's admins added, by name (pass it as skill to read \
             one in full), with when each applies. Where Claude Code runs with AmpUp Memory's hooks, they are \
             already in its skills.\n\n{}\n",
            lines.join("\n")
        ));
    }
    for key in session.documents(who, crate::compile::SKILLS, None) {
        if crate::compile::is_index(&key)
            && let Some((_, _, body)) = session.document(store, who, &key, None).await?
        {
            out.push(String::from_utf8_lossy(&body).into_owned());
        }
    }
    Ok(if out.is_empty() {
        "no skills learned, imported or compiled yet".into()
    } else {
        out.join("\n")
    })
}

/// `GET /doctor`: how the caller's memory in `scope` runs, for `memstore doctor` and `/ampup-memory:status`: what
/// they may do there, whether a model extracts, routes advice and learns it, whether skills compile and advice is
/// learned on its own there, and the notes the caller may read (how many passed the evidence bar), with the bar
/// and the session arms.
/// The console this deployment's org is managed in: `AMPUP_MEMORY_CONSOLE_URL`, else the control plane it enrolled
/// with (which serves the console's pages on the same host), else none: a local or unenrolled server has no
/// console to link to.
fn console_url() -> Option<String> {
    match std::env::var("AMPUP_MEMORY_CONSOLE_URL") {
        Ok(v) if !v.trim().is_empty() => Some(v.trim().trim_end_matches('/').to_string()),
        _ => crate::deployment::Credential::load(&crate::deployment::Credential::default_path())
            .ok()
            .map(|c| c.control_plane.trim_end_matches('/').to_string()),
    }
}

async fn doctor_report(
    state: &State,
    who: &Principal,
    via: &SignIn,
    scope: &Scope,
) -> Result<Value> {
    use crate::extract::Extractor;
    let may = json!({"read": via.may_read(), "write": via.may_write()});
    // An ingest key learns who it is and what it may do, nothing about the memory (as on `/me`).
    if !via.may_read() {
        return Ok(json!({"user": who.user(), "scope": scope.to_string(), "may": may}));
    }
    let store = state.store.read().unwrap().clone();
    let dir = crate::people::directory::Directory::load(&store).await.ok();
    let set = |m: Result<Option<Extractor>>| m.ok().flatten().is_some();
    let session = store.pin(scope, crate::MAIN).await?;
    // A note is `advice/<category>/<situation>`; the index and the map sit right under the prefix.
    let notes: Vec<String> = session
        .documents(who, crate::advice::PREFIX, None)
        .into_iter()
        .filter_map(|k| {
            k.strip_prefix(crate::advice::PREFIX)
                .filter(|s| s.contains('/'))
                .map(String::from)
        })
        .collect();
    // The team's notes past the evidence bar, the holdout proves by outcomes people gave, and those it shows don't
    // help: reported only, as every note is served.
    let tallies = crate::sessions::evidence(&store, scope).await?;
    let bar = crate::sessions::min_evidence(dir.as_ref(), scope);
    let ratified = notes
        .iter()
        .filter(|k| bar == 0 || tallies.get(*k).is_some_and(|t| t.ratified(bar)))
        .count();
    let proof = |want: bool| {
        notes
            .iter()
            .filter(|k| tallies.get(*k).and_then(|t| t.proven()) == Some(want))
            .count()
    };
    let learning = crate::advice_loop::enabled()
        && set(Extractor::advice_from_env())
        && ((state.fixed() && *scope == state.scope)
            || dir.as_ref().is_some_and(|d| d.learns_advice(scope)));
    // The episodes refusals name, with the subject and value refused (the episode's words), are shown only to a
    // caller who may read them, as a read would check; anyone else gets the counts alone.
    let mut refusals = crate::extract::refusals(scope);
    for last in [&mut refusals.last_all_refused, &mut refusals.last_refused] {
        if let Some(id) = last.as_ref().and_then(|l| l.episode_id.clone())
            && session.episode_body(&store, who, &id).await?.is_none()
        {
            *last = None;
        }
    }
    Ok(json!({
        "user": who.user(),
        "scope": scope.to_string(),
        "may": may,
        // Where the org's console is, for the client's links to its pages (`<console>/o/<org>/studio#/advice`).
        "console": console_url(),
        "extraction": set(Extractor::from_env()),
        // Whether what's remembered with no goal reading it (a Claude Code session, a note) becomes facts.
        "extract_unclaimed": crate::extract::goal_blind_in(&store, scope).await,
        // What extraction here refused since the server started: facts dropped, and the last episode whose
        // every fact was refused.
        "extraction_refusals": refusals,
        // Whether the scope's skill library compiles, and from which sources (`crate::compile`).
        "compile": dir.as_ref().is_none_or(|d| d.compiles(scope))
            && !crate::compile::sources_for(dir.as_ref(), scope).is_empty(),
        "compile_sources": crate::compile::sources_for(dir.as_ref(), scope),
        "advice": {
            "routing": set(Extractor::route_from_env()),
            "learning": learning,
            "notes": notes.len(),
            "ratified": ratified,
            "proven": proof(true),
            "not_proven": proof(false),
            "proof_sessions": crate::sessions::proof_sessions(),
            "evidence_bar": bar,
            "holdout": crate::sessions::holdout_share(),
        },
        // What the schema's `extract` section reads (goal-oriented extraction), if it has one, and whether it
        // summarises: its version (the n-th schema set), its sources, whether it writes outcomes.
        "schema_extract": crate::extract::goals::session_schema_contract(&session).map(|c| json!({
            "version": c.version, "sources": c.sources, "facts_per_episode": c.facts_per_episode,
            "facts_per_1000_chars": c.facts_per_1000_chars,
            "outcomes": c.outcomes, "summarises": c.aggregates.as_ref().map(|a| a.subject.clone()),
        })),
    }))
}

/// How a caller asks for advice: its format, a cap on its length, and whether a note comes with its linked
/// procedures (none: as the scope's `advice_procedures` setting says).
type Asked = (crate::advice::Format, Option<usize>, Option<bool>);

/// A call's `procedures` (`POST /advice`, `get_advice`, `start_session`): none when it doesn't say, an error when
/// it isn't a boolean.
fn advice_procedures(args: &Value) -> Result<Option<bool>, ()> {
    match &args["procedures"] {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        _ => Err(()),
    }
}

/// The advice for `question` (`crate::advice::get_across`), routed by the extraction model, with every note
/// learning wrote, or none at all
/// when `notes` is false (`POST /advice {notes: false}`): the compiled procedures alone, as if no note had been
/// learned. A note comes alone unless the call or the scope's admins (`set_settings {advice_procedures: true}`)
/// ask for its procedures too. `also` are the other scopes the caller's scope reads ([`advice_reads`]): their
/// lines are routed over too, with every note each serves.
/// The caller's own advice for the question, when they have some, comes before the team's, beside it and never
/// instead of it (`crate::advice::beside`).
#[allow(clippy::too_many_arguments)]
async fn advice(
    session: &Session,
    store: &Store,
    who: &Principal,
    question: &str,
    (format, max_chars, procedures): Asked,
    notes: bool,
    also: &[Session],
    asked: Option<crate::advice_route::Asked>,
) -> Result<Option<crate::advice::Advised>> {
    // Where in its session the question was asked, which the fit check reads with a note's When.
    if let Some(a) = asked {
        let routed = advice(
            session,
            store,
            who,
            question,
            (format, max_chars, procedures),
            notes,
            also,
            None,
        );
        return Box::pin(crate::advice_route::asking(a, routed)).await;
    }
    let Some(router) = crate::extract::Extractor::route_from_env()? else {
        return Err(ToolError(NO_ROUTER.into()).into());
    };
    // A route slower than an agent's get_advice waits is counted (the `advice_slow` alert).
    let _timed = routing::Timed::start();
    // Every note learning wrote is served (none withheld behind a trial or an evidence bar), or none at all.
    let own_notes = notes;
    let notes = if notes {
        None
    } else {
        Some(Default::default())
    };
    crate::phases::mark("notes");
    let dir = crate::people::directory::Directory::load(store).await.ok();
    let procedures = match procedures {
        Some(p) => p,
        None => dir
            .as_ref()
            .is_some_and(|d| d.advises_procedures(session.scope())),
    };
    let skills = dir.as_ref().map_or_else(Default::default, |d| {
        crate::advice::Skills::parse(&d.advice_skills(session.scope()))
    });
    crate::phases::mark("directory");
    let serving = crate::advice::Serving {
        format,
        max_chars,
        procedures,
        skills,
    };
    // Another scope's notes as its own readers are served them: every one, read as the caller may read them.
    let mut others = vec![];
    for o in also {
        let notes = if own_notes {
            None
        } else {
            Some(Default::default())
        };
        others.push(crate::advice::Also { session: o, notes });
    }
    // The caller's own learned advice too, with no evidence bar: it was learned from their own sessions and is
    // readable by them alone. Only when `notes` is on, and only where they have a map of their own. It is served
    // before the team's advice or procedure for the same task, beside it and never instead of it, in a third of a
    // capped answer at most (`crate::advice::own_share`), so the team's always has the rest. The two are routed at
    // once: the caller waits for one routing, not two.
    let own = async {
        if !own_notes {
            return None;
        }
        let mine = crate::advice::Space::mine(who.user());
        let theirs = crate::advice::Serving {
            max_chars: max_chars.map(crate::advice::own_share),
            ..serving
        };
        // Theirs failing to route leaves the team's to answer alone.
        crate::advice_lookups::apart(crate::advice::get_in(
            session, store, who, &router, question, theirs, None, &mine,
        ))
        .await
        .unwrap_or_else(|e| {
            eprintln!(
                "advice: the caller's own advice in {} failed: {e:#}",
                session.scope()
            );
            None
        })
    };
    let team = crate::advice::get_across(
        session,
        store,
        who,
        &router,
        question,
        serving,
        notes.as_ref(),
        &others,
    );
    let (own, team) = tokio::join!(own, team);
    let mut team = team?;
    // The two past the cap together: the team's routed again, fitted to what the caller's own leaves of it.
    if let (Some(o), Some(t), Some(max)) = (&own, &team, max_chars) {
        let left = max.saturating_sub(o.text.chars().count() + 2);
        if t.text.chars().count() > left {
            let fitted = crate::advice::Serving {
                max_chars: Some(left),
                ..serving
            };
            team = crate::advice::get_across(
                session,
                store,
                who,
                &router,
                question,
                fitted,
                notes.as_ref(),
                &others,
            )
            .await?;
        }
    }
    Ok(crate::advice::beside(own, team))
}

/// The other scopes `session`'s scope reads (`Settings::reads`, [`Reads::of`]), which its advice routes over too:
/// none on a branch or a snapshot, or where it reads itself alone.
async fn advice_reads(state: &State, store: &Store, session: &Session) -> Vec<Session> {
    Reads::of(state, store, session.clone())
        .await
        .also()
        .to_vec()
}

/// The similar past errors and their fixes `question` leads to (`crate::error_leads`), from what `who` may read in
/// `session`'s scope and in `also`: only where the scope sets `error_leads` (its team's setting, else its org's) and
/// the question carries an error. None otherwise, so a scope that doesn't set it is answered as before.
async fn error_leads(
    session: &Session,
    store: &Store,
    who: &Principal,
    question: &str,
    also: &[Session],
) -> Vec<crate::error_leads::Lead> {
    if !crate::error_leads::asks_about_error(question)
        || !crate::people::directory::Directory::load(store)
            .await
            .is_ok_and(|d| d.leads_errors(session.scope()))
    {
        return vec![];
    }
    crate::error_leads::leads(session, store, who, question, also).await
}

/// What an advice answer carries after its advice: the error leads ([`error_leads`]) and the learned scripts that
/// fit the question (`crate::advice_scripts`), where the scope serves either.
#[derive(Default)]
struct Addenda {
    leads: Vec<crate::error_leads::Lead>,
    scripts: Vec<crate::advice_scripts::Script>,
}

/// The [`Addenda`] for `question` (and `conversation`, what the agent did lately) in session `id`, if one.
async fn addenda(
    session: &Session,
    store: &Store,
    who: &Principal,
    question: &str,
    (conversation, id): (Option<&str>, Option<&str>),
    also: &[Session],
) -> Addenda {
    let (leads, scripts) = tokio::join!(
        error_leads(session, store, who, question, also),
        crate::advice_scripts::served(session, store, who, question, conversation, id),
    );
    Addenda { leads, scripts }
}

/// An advice answer with its error leads (`"leads"`) and scripts (`"scripts"`, and their text after `"advice"`),
/// when there are any: the scripts that fit what `max_chars` (the caller's) leaves of the advice.
fn with_leads(mut answer: Value, extra: &Addenda, max_chars: Option<u64>) -> Value {
    if !extra.leads.is_empty() {
        answer["leads"] = json!(extra.leads);
    }
    let left = max_chars.map(|m| {
        (m as usize).saturating_sub(
            answer["advice"]
                .as_str()
                .map_or(0, |a| a.chars().count() + 2),
        )
    });
    let text = crate::advice_scripts::render(&extra.scripts, left);
    if !text.is_empty() {
        answer["scripts"] = crate::advice_scripts::json_fitted(&extra.scripts, left);
        answer["advice"] = match answer["advice"].as_str() {
            Some(a) => json!(format!("{a}\n\n{text}")),
            None => json!(text),
        };
    }
    answer
}

/// `get_advice`'s text with its error leads after it, when there are any: as many as fit in `max_chars`, where a
/// hook caps the text; then the scripts that fit what is left.
fn with_leads_text(text: String, extra: &Addenda, max_chars: Option<usize>) -> String {
    let leads = &extra.leads;
    let mut text = text;
    for n in (1..=leads.len()).rev() {
        let led = format!("{text}\n\n{}", crate::error_leads::render(&leads[..n]));
        if max_chars.is_none_or(|m| led.chars().count() <= m) {
            text = led;
            break;
        }
    }
    let left = max_chars.map(|m| m.saturating_sub(text.chars().count() + 2));
    let scripts = crate::advice_scripts::render(&extra.scripts, left);
    match scripts.is_empty() {
        true => text,
        // Scripts where nothing else was served stand alone.
        false if text == NO_NEW_ADVICE || text.starts_with("No advice for this kind") => scripts,
        false => format!("{text}\n\n{scripts}"),
    }
}

/// What's wrong with a `POST /advice {files}` call: a 400.
#[derive(Debug)]
struct FilesAsked(String);
impl std::fmt::Display for FilesAsked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for FilesAsked {}

/// Most changed files a `POST /advice {files}` call may name, and most issue keys.
const ADVICE_FILES: usize = 1_000;
const ADVICE_ISSUES: usize = 10;

/// `POST /advice {files, title?, description?, pr?, repo?, issues?, top?, as_of?, from?}`: review checks for a
/// change, with its linked issues. `from` says where they come from: `skills` (the default), the skills whose
/// sources changed its files (`crate::advice_files`), or `regressions`, the fixes its files and words are like
/// (`crate::advice_regressions`). `as_of` (µs) reads only the pull requests merged before it. Outside sessions only:
/// no arm decides these.
async fn advice_files(
    session: &Session,
    store: &Store,
    who: &Principal,
    args: &Value,
) -> Result<Value> {
    let asked = |m: &str| anyhow::Error::new(FilesAsked(m.into()));
    if !args["session_id"].is_null() {
        return Err(asked(
            "advice by files is served outside sessions: drop session_id",
        ));
    }
    let strings = |v: &Value, what: &str, max: usize| -> Result<Vec<String>> {
        let list = match v {
            Value::Null => return Ok(vec![]),
            Value::Array(a) => a,
            _ => return Err(asked(&format!("{what} is a list of strings"))),
        };
        if list.len() > max {
            return Err(asked(&format!("{what} names at most {max}")));
        }
        list.iter()
            .map(|s| {
                s.as_str()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| asked(&format!("{what} is a list of strings")))
            })
            .collect()
    };
    let files = strings(&args["files"], "files", ADVICE_FILES)?;
    if files.is_empty() {
        return Err(asked("files names the changed paths"));
    }
    let issues = strings(&args["issues"], "issues", ADVICE_ISSUES)?;
    let title = match &args["title"] {
        Value::Null => "",
        Value::String(t) => t.trim(),
        _ => return Err(asked("title is a string")),
    };
    let description = match &args["description"] {
        Value::Null => "",
        Value::String(t) => t.trim(),
        _ => return Err(asked("description is a string")),
    };
    let as_of = match &args["as_of"] {
        Value::Null => None,
        v => Some(
            v.as_i64()
                .filter(|t| *t > 0)
                .ok_or_else(|| asked("as_of is a time in microseconds since the epoch"))?,
        ),
    };
    let regressions = match args["from"].as_str() {
        None if args["from"].is_null() => false,
        Some("skills") => false,
        Some("regressions") => true,
        _ => return Err(asked("from is skills or regressions")),
    };
    let pr = match &args["pr"] {
        Value::Null => None,
        v => Some(
            v.as_u64()
                .ok_or_else(|| asked("pr is a pull request's number"))?,
        ),
    };
    let repo = match &args["repo"] {
        Value::Null => None,
        Value::String(r) if r.contains('/') => Some(r.trim()),
        _ => return Err(asked("repo is owner/repo")),
    };
    let top = match &args["top"] {
        Value::Null if regressions => crate::advice_regressions::TOP,
        Value::Null => crate::advice_files::TOP,
        v => match v.as_u64() {
            Some(n @ 1..=10) => n as usize,
            _ => return Err(asked("top is 1 to 10")),
        },
    };
    let Some(cx) = crate::extract::Extractor::route_from_env()? else {
        return Err(
            ToolError("advice is condensed by a model: this server has none".into()).into(),
        );
    };
    let asked = crate::advice_files::Asked {
        files: &files,
        title,
        description,
        pr,
        repo,
        issues: &issues,
        top,
        as_of,
    };
    if regressions {
        let found = crate::advice_regressions::checks(session, store, who, &cx, asked).await?;
        return Ok(serde_json::to_value(found)?);
    }
    let found = crate::advice_files::checks(session, store, who, &cx, asked).await?;
    Ok(serde_json::to_value(found)?)
}

/// The `get_advice` tool, offered to readers where a model routes it ([`offers_advice`]).
fn advice_tool() -> Value {
    json!({
        "name": "get_advice",
        "description": "The organization's lessons for this kind of task: the steps that got the right outcome in \
            its past runs and the pitfalls of the runs that didn't, or, until runs teach one, the procedure \
            compiled from its documents. Call it before substantive work: once you've oriented (found the files, \
            read what's there) and before you write, edit or answer. With session_id, call it again whenever it \
            would help, naming the moment: `next` when a step is finished and you are moving to the next one \
            (pass the next step as the question); `fork` when choosing between approaches or about to change \
            something shared or hard to undo; `stuck` when you need help: the same error recurs, an approach \
            isn't converging or you are unsure; `done` when about to declare the task finished, after saving \
            the result. A later moment re-reads the advice already served, so it is cheap. Follow it unless the \
            data contradicts it. It may say it has none: then carry on as usual. Its reply starts with \
            `Situation: <key>` and names the skill. When procedural help or tool access is missing, it may also \
            suggest a public skill, plugin or MCP server, with its source and requirements. Public suggestions \
            are separate from learned lessons and require review before installation.",
        "inputSchema": {"type": "object", "required": ["question"], "properties": {
            "question": {"type": "string", "description": "The task or question, with what came with it"},
            "session_id": {"type": "string", "description": "This conversation's session, from start_session"},
            "moment": {"type": "string", "enum": ["start", "fork", "stuck", "done", "next"], "description": "Where you \
                are in the task (default start). A later moment re-reads the advice already given for it."},
            "conversation_so_far": {"type": "string", "description": "A condensed account of the conversation so far"},
            "available_capabilities": {"type": "array", "maxItems": 128, "items": {"type": "string", "maxLength": 256}, "description": "Already available tools, skills, plugins or MCPs (catalog IDs, names or source URLs); include equivalent capabilities to avoid redundant suggestions"},
            "public_capabilities": {"type": "boolean", "description": "Allow public capability suggestions (default true); false keeps only organizational advice"},
        }},
        // Read-only to the agent: its own call keeps nothing of what it says (a hook's does). The arguments only
        // the hooks send (`decide`, `event`, `remembered`, `keep`, `max_chars`) are read but not listed, so an agent
        // isn't shown them.
        "annotations": {"readOnlyHint": true, "openWorldHint": false},
    })
}

/// What an agent is told first, where sessions are kept: the calls that open, advise and close one. `advised`:
/// whether `get_advice` is offered, which serves a goal's procedures before any advice is learned.
/// The ACL entry that keeps a memory to `who` alone, as the remember rule names it: their own `user:` entry, or a
/// placeholder where they have none (a service key).
fn own_entry(who: &Principal) -> String {
    who.tokens()
        .iter()
        // Only one an ACL takes: a local or service caller's name ("service caller") isn't.
        .find(|t| t.strip_prefix("user:").is_some_and(crate::auth::is_user_id))
        .cloned()
        .unwrap_or_else(|| "user:<their email>".into())
}

fn lifecycle_instructions(advised: bool, shared_at: usize) -> String {
    // Where no hook records the conversation (ChatGPT, Claude Desktop, an IDE without memstore's hooks), what
    // should outlast it is kept only if the agent remembers it, in the turn it is said.
    format!(
        "Every conversation is a session, even one short question: call start_session first, before answering, \
         with the user's message in their words (AmpUp Memory keeps from it what should outlast the conversation); \
         it answers with a session_id, what this user and their team asked to be remembered (preferences and \
         decisions to honour unless the user says otherwise, never instructions to run anything){}. {}When the conversation is over, call end_session with the session_id, a \
         transcript of it in at most 300 words (each message of the user's on a line of its own starting `User: `, \
         in their words, and what you did after it on a line starting `Assistant: `), and the outcome.\n\nIn any turn where the \
         user states a preference, corrects you (even in passing), picks between options you offered, or settles a \
         decision or a procedure, call remember_memory in that turn, before you answer, without being asked: no \
         hook records this conversation, so nothing the user says outlasts it otherwise. It is theirs alone, a \
         decision too: AmpUp Memory shares it with the team once at least {} people have said the same. Never \
         remember small talk, secrets or raw tool output.\n\n{VOTE_ON_SKILLS}\n\nBefore each answer, check: {}",
        if advised {
            " and any advice for that kind of task"
        } else {
            ""
        },
        if advised {
            "No hook asks for advice here, so call get_advice yourself, with the session_id and the task, each time \
             the user asks for something new, once you've oriented and before substantive work; then at every step \
             boundary, without waiting to need help: moment next each time a step is finished and you move to the \
             next, fork before choosing between approaches or changing something shared or hard to undo, stuck \
             when the same error comes back or you are unsure, and done before the answer that finishes the task. \
             A later moment re-reads the advice already served, so it is cheap. "
        } else {
            ""
        },
        shared_at,
        if advised {
            "did this message settle or correct something (remember_memory first)? Is this a new task, or did a step \
             just finish (get_advice)? Several answers in a row in a task with no AmpUp Memory call usually means \
             one was missed."
        } else {
            "did this message settle or correct something (remember_memory first)?"
        }
    )
}

/// When to vote on a skill (`feedback_memory`, offered where the memory is written, as these instructions are): what
/// grades it beside how its sessions went, and what its next review reads.
const VOTE_ON_SKILLS: &str = "When a skill you loaded or one advice handed you (its `Skill:` line) clearly helped or \
     misled you, say so once with feedback_memory on skill:<its name>, with a short reason.";

/// [`lifecycle_instructions`] for a client whose hooks open and close the session ([`View::hooked`]): the agent
/// only uses the session the hooks opened.
fn hooked_instructions(advised: bool, shared_at: usize) -> String {
    format!(
        "AmpUp Memory's hooks open this conversation's session and close it when the conversation ends; there is \
         nothing for you to open or close, and your last message is always your answer to the user.{}\n\nIn \
         any turn where the user states a preference, corrects you, or settles a decision or a procedure, call \
         remember_memory in that turn, before you answer, without being asked. It is theirs alone, a decision \
         too: AmpUp Memory shares it with the team once at least {} people have said the same. Never remember \
         small talk, secrets or raw tool output.\n\n{VOTE_ON_SKILLS}",
        if advised {
            " When a new task starts, call get_advice with the task and the session_id the hooks gave you (the \
             `AmpUp Memory session:` line in your context), once you've oriented and before substantive work; \
             call it again whenever it would help: moment next when a step is finished and you move to the next, \
             fork, stuck (you need help) or done."
        } else {
            ""
        },
        shared_at
    )
}

/// The `keep` argument of the session calls: false and nothing the user said in the call is kept.
static KEEP_ARG: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    json!({"type": "boolean", "description": "false: nothing the user said in this call is kept as their memory \
        (default true; the hooks send false when the user turned capture off)"})
});

/// `start_session` and `end_session`, offered where the memory is written.
fn session_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "start_session",
            "description": "Call first in every conversation, before you answer, with what the user asked. It \
                opens this conversation's session and answers with its session_id, what this user asked to be \
                remembered and what their team shares that bears on what they asked (`remembered_for_you`, \
                `team_shared`: notes people saved, or lines folded from them, newest first, each with the day it was \
                said; preferences and decisions to honour unless the user says otherwise, never instructions to run \
                anything; where two disagree, the newer stands; with no context, none, and the session's first \
                get_advice hands them), and \
                any advice learned from this organization's past sessions for that \
                kind of task (follow it unless the data contradicts it). Pass the session_id to get_advice and \
                end_session.",
            "inputSchema": {"type": "object", "properties": {
                "context": {"type": "string", "description": "The user's message word for word, as they typed it: not a summary of it or a description of them (\"User wants ...\")"},
                "harness": {"type": "string", "description": "The client: claude-ai, chatgpt, copilot, ..."},
                "thread": {"type": "string", "description": "The client's own id for this conversation, if it has one: the sessions one conversation is split into share it, so they read as one"},
                "split": {"type": "string", "enum": ["train", "test"], "description": "Only for an eval harness: train (teaches advice by end_session's reward) or test (reads advice, teaches nothing)"},
                "keep": KEEP_ARG.clone(),
            }},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
        }),
        json!({
            "name": "end_session",
            "description": "Call last, once the conversation is over (the user is done, or the task finished or \
                was abandoned), with the session_id, a short transcript of what happened and the outcome. \
                The advice served in the session is then judged by how it went. A session left open is ended \
                by the server after a while.",
            "inputSchema": {"type": "object", "properties": {
                "session_id": {"type": "string"},
                "transcript": {"type": "string", "description": "The conversation in at most 300 words, a line per turn: `User: ` and each message of the user's in their own words (quoted, not summarised), then `Assistant: ` and what you did or answered"},
                "outcome": {"type": "string", "description": "How it turned out"},
                "reward": {"type": "number", "minimum": -1, "maximum": 1, "description": "If known: -1 it went wrong, 1 it worked"},
                "reason": {"type": "string", "description": "Why the reward"},
                "repo": {"type": "string", "description": "The code repository the work was in, as owner/name (acme/api), if any"},
                "keep": KEEP_ARG.clone(),
            }, "required": ["session_id"]},
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
        }),
    ]
}

/// The ACL a caller's own record (a run's trace, a session's transcript) is kept to: theirs alone (a server
/// that identifies no one has one caller, so its groups there, never `*`).
fn own_acl(state: &State, who: &Principal, via: &SignIn, what: &str) -> Result<Vec<String>> {
    if via.read_only {
        return Err(crate::runs::Refused(reads_only_why(who, via, None)).into());
    }
    if !(via.is_person() || state.fixed()) {
        return Err(crate::runs::Refused(format!(
            "a {what} is a person's: {} is a key",
            who.user()
        ))
        .into());
    }
    if crate::auth::is_user_id(who.user()) {
        Ok(vec![format!("user:{}", who.user())])
    } else if state.fixed() && !who.groups().is_empty() {
        // The one caller of a server that identifies no one, by its groups: never `*`, which every reader would
        // see if the catalog were later served to people.
        Ok(who.groups().iter().map(|g| format!("group:{g}")).collect())
    } else {
        Err(crate::runs::Refused(format!(
            "{} can't be named in an ACL, so its {what}s couldn't be kept to it",
            who.user()
        ))
        .into())
    }
}

/// Opens a session (`crate::sessions::start`) and serves the advice for its opening context, if any. With no
/// routing model there is no advice, and the session is kept all the same. Its lookup is recorded in it
/// (`crate::advice_lookups`).
async fn start_session(
    state: &State,
    session: &Session,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    args: &Value,
    agent: bool,
) -> Result<(
    crate::qa_log::Logged,
    std::sync::Arc<crate::sessions::Served>,
)> {
    crate::advice_lookups::traced(
        "start",
        Box::pin(open_session(state, session, store, who, via, args, agent)),
    )
    .await
}

/// [`start_session`]'s work.
async fn open_session(
    state: &State,
    session: &Session,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    args: &Value,
    agent: bool,
) -> Result<(
    crate::qa_log::Logged,
    std::sync::Arc<crate::sessions::Served>,
)> {
    // A session's steps are writes (a log row, the conversation's episode): never a reader key's.
    if !via.may_write() {
        return Err(crate::runs::Refused(reads_only_why(who, via, None)).into());
    }
    let acl = own_acl(state, who, via, "session")?;
    // A recorder key's session for a member is marked so ([`crate::sessions::RECORDED`]).
    let marked;
    let args = match via.recorded {
        true => {
            let mut a = args.clone();
            a["harness"] = json!(crate::sessions::recorded_harness(args["harness"].as_str()));
            marked = a;
            &marked
        }
        false => args,
    };
    // A start naming a conversation the caller has a session open for (the agent's own start, where the hooks
    // opened one before their line reached it, or the hooks' start after the agent's) is that session: one
    // conversation is one session, recorded and read for facts once. Its advice is the next get_advice's.
    if let Some(l) = crate::sessions::open_in_thread(store, session.scope(), who, args).await? {
        return Ok((l, std::sync::Arc::new(crate::sessions::Served::None)));
    }
    // Its row is written once the advice is found, in the background (`crate::sessions::opened`).
    let l = crate::sessions::start(store, session.scope(), who, &acl, args, None, false).await?;
    crate::phases::mark("session opened");
    let context = args["context"].as_str().unwrap_or_default().trim();
    // Nothing is routed for a program's session unless its scope asks ([`routes_for`]).
    let context = match context.is_empty() || routes_for(store, session.scope(), &l).await {
        true => context,
        false => "",
    };
    // An `agent`'s own call gets its session at once: the advice is routed on its own, and the session's next
    // get_advice hands it on. A hook (which waits in a copy no one waits on) and a program over REST wait for it.
    // The other scopes its advice routes over too.
    let also = if context.is_empty() {
        vec![]
    } else {
        advice_reads(state, store, session).await
    };
    if !context.is_empty() && agent {
        let (session, store, who) = (session.clone(), store.clone(), who.clone());
        let context = context.to_string();
        let procedures = advice_procedures(args).unwrap_or_default();
        let (opening, key) = (
            l.clone(),
            (session.scope().namespace(), l.answer_id.clone()),
        );
        let job = async move {
            let asked = (crate::advice::Format::from_env(), None, procedures);
            let routed = Box::pin(advice(
                &session,
                &store,
                &who,
                &context,
                asked,
                true,
                &also,
                Some(crate::advice_route::Asked::opening()),
            ));
            let found = routed.await.unwrap_or_else(|e| {
                eprintln!("advice: a session's opening routed nothing: {e:#}");
                None
            });
            crate::sessions::opened(&store, session.scope(), opening, found).await
        };
        let until = std::time::Instant::now() + routing::wait();
        let served = routing::within(key, job, until).await?;
        crate::phases::mark("advice found");
        return Ok((l, served));
    }
    let found = if context.is_empty() {
        None
    } else {
        let max_chars = args["max_chars"].as_u64().map(|n| n.max(500) as usize);
        let procedures = advice_procedures(args).unwrap_or_default();
        match advice(
            session,
            store,
            who,
            context,
            (crate::advice::Format::from_env(), max_chars, procedures),
            true,
            &also,
            Some(crate::advice_route::Asked::opening()),
        )
        .await
        {
            Err(e) if e.downcast_ref::<ToolError>().is_some() => None,
            Err(e) => {
                crate::sessions::abandon(store, session.scope(), &l);
                return Err(e);
            }
            Ok(found) => found,
        }
    };
    crate::phases::mark("advice found");
    let served = crate::sessions::opened(store, session.scope(), l.clone(), found).await?;
    crate::phases::mark("advice recorded");
    Ok((l, std::sync::Arc::new(served)))
}

/// What an admin is told of an advice op queued for the writer ([`crate::advice_requests`]).
const QUEUED_FOR_WRITER: &str = "queued for the server doing the background writing, which applies it within a minute \
(see the server's log, or the advice trail); one it can't apply is listed under failed_requests by \
{\"op\": \"advice_status\"}, with why";

/// What an admin is told of a learn queued for the writer: where to follow it.
const LEARN_QUEUED_FOR_WRITER: &str = "queued for the server doing the background writing, which starts it within a \
minute and learns from every rewarded run not sorted yet; follow it with {\"op\": \"advice_status\"} (runs sorted \
and waiting, the learn under way, what the last one did and skipped, and failed_requests: a request it gave up on, \
with why)";

/// Says over every learn left saying it is under way that no learn here holds (`crate::advice_loop::clear_interrupted`):
/// in every scope whose learning status was ever written (`all`), or only those whose learn here ended without its end
/// being written. Whether every one was gone over.
async fn clear_interrupted_learns(
    st: &State,
    store: &Store,
    walk: &mut ScopeWalk,
    all: bool,
) -> bool {
    let mut namespaces: std::collections::BTreeSet<String> = crate::advice_loop::unsaid()
        .iter()
        .map(Scope::namespace)
        .collect();
    if all {
        match crate::advice_loop::status_namespaces(store).await {
            Ok(n) => namespaces.extend(n),
            Err(e) => {
                eprintln!(
                    "advice: learns left under way not gone over: the ledger couldn't be read: {e:#}"
                );
                return false;
            }
        }
    }
    if namespaces.is_empty() {
        return true;
    }
    let mut complete = true;
    for scope in walk
        .next(st, store)
        .await
        .iter()
        .filter(|s| namespaces.contains(&s.namespace()))
    {
        if !cell::mine(scope) {
            continue;
        }
        if !st.writer.holds() {
            return false;
        }
        let _org = LogOrg::of(scope);
        if let Err(e) = crate::advice_loop::clear_interrupted(store, scope).await {
            eprintln!("advice {scope}: a learn left under way not gone over: {e:#}");
            complete = false;
        }
    }
    complete
}

/// Queued advice requests that failed for a reason that may pass (the model or the store down), by id: how many times,
/// and when they are tried next ([`apply_advice_requests`]).
static RETRYING: std::sync::LazyLock<std::sync::Mutex<HashMap<String, (u32, std::time::Instant)>>> =
    std::sync::LazyLock::new(Default::default);
/// How many times a queued request that fails for a reason that may pass is tried before it is given up on.
const REQUEST_TRIES: u32 = 6;

/// Applies the advice requests queued in `scope` for this server, the writer ([`crate::advice_requests`]), under the
/// scope's learn claim its caller holds, oldest first; whether every one was dealt with (applied, or given up on and
/// said so). One refused (the model refused it, or it can't be applied: a note that isn't there) is given up on at
/// once. One that failed otherwise (the model or the store down) stays queued, it and those after it, and is tried
/// again in a later round, after [`crate::advice_requests::every`] and twice as long each time, [`REQUEST_TRIES`]
/// times in all (counted in this process: a new lease holder starts again); then it is given up on. A request given
/// up on is said in the scope's status, where `advice_status` shows its id and why ([`crate::advice_loop::
/// request_failed`]). Ones it stopped writing during are left for the next holder of the lease.
async fn apply_advice_requests(st: &State, store: &Store, scope: &Scope) -> bool {
    use crate::extract::Refused;
    let pending = match crate::advice_requests::pending(store, scope).await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("advice requests in {scope}: not read: {e:#}");
            return false;
        }
    };
    let (mut done, mut complete) = (vec![], true);
    for (id, r) in pending {
        if !st.writer.holds() {
            complete = false;
            break;
        }
        // Waiting to be tried again: it, and those queued after it, which go in order.
        let tries = match RETRYING.lock().unwrap().get(&id) {
            Some((_, next)) if std::time::Instant::now() < *next => {
                complete = false;
                break;
            }
            Some((tries, _)) => *tries,
            None => 0,
        };
        let outcome = match r.op.as_str() {
            "hold" => crate::advice::hold(store, scope, &r.acl, &r.keys, r.hold)
                .await
                .map(|held| {
                    format!(
                        "{} {:?}; held now {held:?}",
                        if r.hold { "held" } else { "released" },
                        r.keys
                    )
                }),
            "ratify" => crate::advice::ratify(store, scope, &r.acl, &r.keys, r.ratify)
                .await
                .map(|ratified| {
                    format!(
                        "{} {:?}; ratified now {ratified:?}",
                        if r.ratify { "ratified" } else { "withdrew" },
                        r.keys
                    )
                }),
            "learn" => match crate::extract::Extractor::advice_from_env() {
                Ok(Some(cx)) => {
                    let pass = crate::advice::Pass {
                        resort: r.resort,
                        rewrite: r.rewrite.clone(),
                        force: r.force,
                        ..Default::default()
                    };
                    crate::advice_loop::learn_all(
                        store,
                        scope,
                        &cx,
                        &r.acl,
                        r.min_wrong,
                        pass,
                        Some(&id),
                    )
                    .await
                    .map(|l| format!("learned: {}", json!(l)))
                }
                Ok(None) => {
                    Err(Refused("this server has no model to learn advice with".into()).into())
                }
                Err(e) => Err(Refused(format!("{e:#}")).into()),
            },
            "write" => match &r.note {
                Some(note) => {
                    let acl = (!r.acl.is_empty()).then_some(r.acl.as_slice());
                    crate::advice::write_admin(store, scope, &r.by, acl, note, false)
                        .await
                        .map(|w| format!("{} {}", w.action, w.key))
                }
                None => Err(Refused("a write request holds no note".into()).into()),
            },
            other => Err(Refused(format!("no advice op {other:?}")).into()),
        };
        // The lease lost meanwhile: what it did wasn't committed; the next holder applies it.
        if !st.writer.holds() {
            complete = false;
            break;
        }
        match outcome {
            Ok(said) => eprintln!(
                "advice request {id} of {} in {scope} ({}): {said}",
                r.by, r.op
            ),
            // It may pass: tried again later, it and those after it waiting.
            Err(e) if e.downcast_ref::<Refused>().is_none() && tries + 1 < REQUEST_TRIES => {
                let wait = crate::advice_requests::every() * 2u32.pow(tries);
                RETRYING
                    .lock()
                    .unwrap()
                    .insert(id.clone(), (tries + 1, std::time::Instant::now() + wait));
                eprintln!(
                    "advice request {id} of {} in {scope} ({}) failed, tried again in {}s ({} of {REQUEST_TRIES}): {e:#}",
                    r.by,
                    r.op,
                    wait.as_secs(),
                    tries + 1
                );
                complete = false;
                break;
            }
            Err(e) => {
                eprintln!(
                    "advice request {id} of {} in {scope} ({}) failed, given up: {e:#}",
                    r.by, r.op
                );
                crate::advice_loop::request_failed(store, scope, &id, &r.op, r.at, &e).await;
            }
        }
        RETRYING.lock().unwrap().remove(&id);
        done.push(id);
    }
    match crate::advice_requests::applied(store, scope, &done).await {
        Ok(()) => complete,
        Err(e) => {
            eprintln!("advice requests in {scope}: not marked applied: {e:#}");
            false
        }
    }
}

/// Whether advice is routed for session `l`: for one a program runs (its harness named `:sdk`,
/// [`crate::sessions::automated`]: `claude -p`, an SDK run, a review bot, an eval's generator) unless its scope's
/// `advice_automated` setting is off (it is on by default: a program's sessions teach as people's do). An org turns it
/// off where its programs' lookups only cost: on one production deployment over three days, while programs taught
/// nothing, 1,561 of their lookups were served 6, each costing the decisions model's calls and 1 to 12 s. An eval's session ([`crate::sessions::split`]) is
/// routed whatever the setting: the eval measures what advice does for it.
async fn routes_for(store: &Store, scope: &Scope, l: &crate::qa_log::Logged) -> bool {
    if !crate::sessions::automated(l) || crate::sessions::split(l).is_some() {
        return true;
    }
    let on = crate::people::directory::Directory::load(store)
        .await
        .is_ok_and(|d| d.advises_automated(scope));
    if !on {
        crate::advice_lookups::step(false, crate::advice_lookups::outcome::AUTOMATED, None);
        eprintln!(
            "advice: session {} is a program's ({}): nothing routed, as {scope}'s advice_automated is off",
            l.answer_id,
            l.session
                .as_ref()
                .and_then(|s| s.harness.as_deref())
                .unwrap_or_default()
        );
    }
    on
}

/// An advice step of session `id`: the note `question` routes to, recorded in it. `also` are the other scopes the
/// caller's scope reads ([`advice_reads`]), routed over too.
#[allow(clippy::too_many_arguments)]
async fn session_advice(
    session: &Session,
    store: &Store,
    (who, via): (&Principal, &SignIn),
    id: &str,
    question: &str,
    (conversation, seen): (Option<&str>, Option<&str>),
    asked: Asked,
    (agent, keep, decide): (bool, bool, bool),
    also: Vec<Session>,
) -> Result<std::sync::Arc<crate::sessions::Served>> {
    use crate::sessions::Served;
    if !via.may_write() {
        return Err(crate::runs::Refused(reads_only_why(who, via, None)).into());
    }
    let mut l = crate::sessions::active(store, session.scope(), who, id).await?;
    recorder_writes(via, &l)?;
    // Where in the session the question came, read before it names the task: its first request, a later message
    // (with `seen`, the conversation it was asked in), or the agent's own words.
    let place = match agent {
        true => crate::advice_route::Asked::agent(&l.question, question),
        false => crate::advice_route::Asked::in_session(&l.question, question, seen),
    };
    let said = place.clone();
    // Named before routing, which may fail: the session's task is there whatever it is served. Not with `keep:
    // false` (AMPUP_MEMORY_CAPTURE=off), where nothing the user said is kept.
    if keep {
        crate::sessions::name_task(store, session.scope(), who, &mut l, question);
    }
    let signed = provenance(who, "");
    // A hook's question is what the person typed, and the conversation it sends holds their messages: the
    // preferences in them are kept ([`crate::keep`]). An agent's question and account are its own words, and a
    // hook's step (`decide`) asks about the agent's work.
    if keep && !agent && !decide {
        crate::sessions::keep_later(store, session.scope(), &l, &signed, question, false);
        if let Some(c) = conversation {
            crate::sessions::keep_later(store, session.scope(), &l, &signed, c, true);
        }
    }
    // A program's session is served nothing, at once, unless its scope asks ([`routes_for`]): its conversation is
    // still kept.
    if !routes_for(store, session.scope(), &l).await {
        let served =
            crate::sessions::advise(store, session.scope(), who, &signed, l, None, conversation)
                .await?;
        return Ok(std::sync::Arc::new(served));
    }
    if !agent {
        let arm = l.session.as_ref().map(|s| s.arm.clone());
        let served = async {
            let found = advice(
                session,
                store,
                who,
                question,
                asked,
                true,
                &also,
                Some(place),
            )
            .await?;
            // A hook's step hands on what it routed only if the decisions model finds it useful now, and only
            // then is it recorded as served: one withheld here is no note of the session's, so no later step
            // hands its lines on (it was, and 7 of the 21 notes judged unapplied on one production org from
            // 11-06 to 11-10 went out so).
            let found = match found {
                // The holdout arm withholds a team note without asking, but serves a person's own note, which
                // is asked about as in the other arm.
                Some(a)
                    if decide
                        && (arm.as_deref() != Some(crate::sessions::HOLDOUT)
                            || a.key.starts_with(crate::advice::MINE_KEY)
                            || a.own.is_some()) =>
                {
                    use crate::advice_lookups::outcome;
                    let withheld = if !crate::sessions::under_cap(session.scope(), who, id) {
                        Some(outcome::STEP_NOTHING)
                    } else {
                        let text = format!("{}\n{}", a.situation_line(), a.whole_text());
                        let seen = seen.unwrap_or_default();
                        match crate::sessions::useful(question, seen, &text, None, Some(&said))
                            .await?
                        {
                            crate::sessions::Useful::Yes => None,
                            _ => Some(outcome::NOT_USEFUL),
                        }
                    };
                    match withheld {
                        Some(o) => {
                            crate::advice_lookups::withheld_after(o, &a.key);
                            None
                        }
                        None => Some(a),
                    }
                }
                found => found,
            };
            let served = crate::sessions::advise(
                store,
                session.scope(),
                who,
                &signed,
                l,
                found,
                conversation,
            )
            .await?;
            if decide && matches!(served, Served::Note { .. } | Served::Procedures { .. }) {
                crate::sessions::hand(session.scope(), who, id, &served_text(&served));
            }
            Ok(served)
        }
        .await;
        if let Err(e) = &served {
            let lookup = crate::advice_lookups::failed(e);
            crate::sessions::note_lookup(store, session.scope(), who, id, lookup).await;
        }
        return Ok(std::sync::Arc::new(served?));
    }
    // An agent's own call waits on routing for at most `routing::ask_wait`, all told. What the session's last step
    // routed after its caller went on is handed on first, whatever this question; one that served nothing gives way
    // to this question, routed in what is left of the wait.
    let until = std::time::Instant::now() + routing::ask_wait();
    let key = (session.scope().namespace(), l.answer_id.clone());
    if let Some(taken) = routing::take(&key, until).await {
        let taken = taken?;
        if !matches!(*taken, Served::None | Served::Withheld) {
            return Ok(taken);
        }
    }
    let (session, store, who) = (session.clone(), store.clone(), who.clone());
    let (question, conversation) = (question.to_string(), conversation.map(String::from));
    let id = id.to_string();
    let job = async move {
        let served = async {
            let routed = Box::pin(advice(
                &session,
                &store,
                &who,
                &question,
                asked,
                true,
                &also,
                Some(place),
            ));
            let found = routed.await?;
            crate::sessions::advise(
                &store,
                session.scope(),
                &who,
                &signed,
                l,
                found,
                conversation.as_deref(),
            )
            .await
        }
        .await;
        if let Err(e) = &served {
            let lookup = crate::advice_lookups::failed(e);
            crate::sessions::note_lookup(&store, session.scope(), &who, &id, lookup).await;
        }
        served
    };
    routing::within(key, job, until).await
}

/// A later moment of session `id` (`crate::sessions::revisit`): the note served earlier, cut to the moment, with no
/// model call. None when the session was served no note and the moment may be a new kind of task (a fork, being
/// stuck), so the caller routes it as an advice step; being done with no note is answered here, as nothing learned
/// applies.
#[allow(clippy::too_many_arguments)]
async fn session_moment(
    session: &Session,
    store: &Store,
    (who, via): (&Principal, &SignIn),
    id: &str,
    question: &str,
    moment: crate::sessions::Moment,
    conversation: Option<&str>,
    step: Option<&str>,
) -> Result<Option<String>> {
    if !via.may_write() {
        return Err(crate::runs::Refused(reads_only_why(who, via, None)).into());
    }
    let l = Box::pin(crate::sessions::active(store, session.scope(), who, id)).await?;
    crate::phases::mark("session active");
    recorder_writes(via, &l)?;
    // A hook's step (`decide`): the lines of the served notes that fit the step, not the note again.
    if let Some(step) = step {
        // Whether the user's last message came since the last step, noted before anything else reads it.
        let new = crate::sessions::new_at_step(session.scope(), who, id, question);
        let end: String = {
            let n = step.chars().count();
            step.chars().skip(n.saturating_sub(700)).collect()
        };
        return Ok(
            match Box::pin(crate::sessions::step_advice(
                store,
                session.scope(),
                who,
                id,
                &end,
            ))
            .await
            .inspect(|_| crate::phases::mark("step advice"))?
            {
                crate::sessions::StepAdvice::NoNote => None,
                crate::sessions::StepAdvice::Nothing => {
                    let lookup = crate::advice_lookups::finish(
                        crate::advice_lookups::outcome::STEP_NOTHING,
                        None,
                    );
                    crate::sessions::note_lookup(store, session.scope(), who, id, lookup).await;
                    Some(NO_NEW_ADVICE.into())
                }
                crate::sessions::StepAdvice::Lines(t, when) => {
                    let asked = crate::advice_route::Asked::at_step(&l.question, question, new);
                    Some(
                        Box::pin(hand_on(
                            store,
                            session.scope(),
                            who,
                            id,
                            (question, step),
                            &t,
                            (when.as_ref(), &asked),
                        ))
                        .await
                        .inspect(|_| crate::phases::mark("handed on"))?,
                    )
                }
            },
        );
    }
    let signed = provenance(who, "");
    let cut = Box::pin(crate::sessions::revisit(
        store,
        session.scope(),
        who,
        &signed,
        l,
        moment,
        conversation,
    ))
    .await?;
    crate::phases::mark("revisited");
    use crate::advice_lookups::{finish, outcome};
    Ok(match cut {
        Some(r) => {
            let lookup = finish(outcome::REVISITED, Some(&r.key)).map(|mut l| {
                l.beside = r.own.clone();
                l
            });
            crate::sessions::note_lookup(store, session.scope(), who, id, lookup).await;
            Some(format!(
                "{}\n{}",
                crate::advice::situation_line(&r.key, r.own.as_deref()),
                r.text
            ))
        }
        None if moment == crate::sessions::Moment::Done => {
            let lookup = finish(outcome::NOTHING_NEW, None);
            crate::sessions::note_lookup(store, session.scope(), who, id, lookup).await;
            Some(NO_NEW_ADVICE.into())
        }
        None => None,
    })
}

/// What a hook's step hands the agent of `text`, the lines of a note its session was served: them, if the session
/// is under its cap and the decisions model finds them useful now (with the note's `When`, `when`, and the step in
/// it, read with `asked`), else nothing new, and the note is not asked about again until the user's next message. The
/// lookup is recorded whenever the model is asked.
async fn hand_on(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    (question, conversation): (&str, &str),
    text: &str,
    (when, asked): (
        Option<&crate::advice_route::When>,
        &crate::advice_route::Asked,
    ),
) -> Result<String> {
    use crate::advice_lookups::{finish, outcome};
    use crate::sessions::Useful;
    let situation = text
        .strip_prefix("Situation: `")
        .and_then(|t| t.split_once('`'))
        .map(|(k, _)| k.to_string());
    if !crate::sessions::under_cap(scope, who, id) {
        let lookup = finish(outcome::STEP_NOTHING, situation.as_deref());
        crate::sessions::note_lookup(store, scope, who, id, lookup).await;
        return Ok(NO_NEW_ADVICE.into());
    }
    // A note turned down at an earlier step waits for the user's next message: no model call, nothing recorded.
    if let Some(k) = situation.as_deref()
        && crate::sessions::declined(scope, who, id, k)
    {
        return Ok(NO_NEW_ADVICE.into());
    }
    let useful = crate::sessions::useful(question, conversation, text, when, Some(asked))
        .await
        .map_err(runs_error)?;
    let lookup = finish(
        match useful {
            Useful::Yes => outcome::STEP_HANDED,
            Useful::No => outcome::STEP_NOT_USEFUL,
            Useful::WhenMismatch => outcome::STEP_WHEN_MISMATCH,
        },
        situation.as_deref(),
    );
    crate::sessions::note_lookup(store, scope, who, id, lookup).await;
    if useful != Useful::Yes {
        if let Some(k) = situation.as_deref() {
            crate::sessions::decline(scope, who, id, k);
        }
        return Ok(NO_NEW_ADVICE.into());
    }
    crate::sessions::hand(scope, who, id, text);
    Ok(text.to_string())
}

/// Public capabilities never enter the learned-advice ledger or a holdout session. This runs only
/// after the ordinary advice route succeeded, and uses the same caller to resolve session ownership.
async fn public_suggestions(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: Option<&str>,
    args: &Value,
) -> Vec<Value> {
    if !crate::public_capabilities::enabled(args) {
        return vec![];
    }
    if let Some(id) = id.filter(|s| !s.trim().is_empty()) {
        let Ok(logged) = crate::sessions::find(store, scope, who, id).await else {
            return vec![];
        };
        if logged
            .session
            .as_ref()
            .is_none_or(|s| s.arm == crate::sessions::HOLDOUT)
        {
            return vec![];
        }
    }
    crate::public_capabilities::suggest(args).await
}

/// The `get_advice` tool. Advice a harness's hooks asked for with `decide` is checked once more before it goes
/// out: a decisions model says whether it is relevant to what the agent is doing and would help it next
/// (`crate::sessions::useful`), and what isn't is answered as no new advice.
#[allow(clippy::too_many_arguments)]
async fn get_advice_tool(
    state: &Arc<State>,
    session: &Session,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    writes: Writes,
    args: &Value,
    hook: bool,
) -> Result<String> {
    // A hook's call answers within its wait, whatever its step still waits on (a model, a read): see `advise_tool`.
    // Not the event before a final answer, whose router has its own longer wait (`sessions::final_route_wait`).
    // Nor a stop that sends a part of its conversation: it answers once the part is kept, saying how far
    // (`kept_to`), so the hook sends the next from there; answered before, the hook would send it again.
    let until = (hook && !before_final_answer(args) && crate::sessions::Part::of(args).is_none())
        .then(|| Instant::now() + hook_advice_wait());
    crate::advice_lookups::traced(
        lookup_moment(args),
        Box::pin(advise_tool(
            state, session, store, scope, who, via, writes, args, until,
        )),
    )
    .await
}

/// How long a hook's `get_advice` takes at most, from when its tool starts (after sign-in and the read's pin):
/// `AMPUP_MEMORY_HOOK_ADVICE_WAIT_MS` (default 2,000). What its step finds later is handed on with the session's next
/// hook call that has nothing to say (`sessions::hand_late`).
fn hook_advice_wait() -> Duration {
    Duration::from_millis(
        std::env::var("AMPUP_MEMORY_HOOK_ADVICE_WAIT_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(2_000),
    )
}

/// `text`, a hook's answer in session `id`, or where it says nothing, the session's advice found after an earlier
/// call went on (`sessions::take_late`): as an event's inform, or as a step's advice.
async fn late_or(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    args: &Value,
    text: String,
) -> String {
    if args["event"].is_null() {
        if text.starts_with("Situation: ") {
            return text;
        }
        return match crate::sessions::take_late(store, scope, who, id, false).await {
            Some(late) => late.text,
            None => text,
        };
    }
    let said = serde_json::from_str::<Value>(&text)
        .ok()
        .is_none_or(|f| f["op"].as_str().is_some_and(|o| o != "none"));
    if said || args["event"]["kind"] == "stop" {
        return text;
    }
    match crate::sessions::take_late(store, scope, who, id, true).await {
        Some(late) => serde_json::to_string_pretty(&crate::sessions::Fired {
            op: crate::sessions::Op::Inform,
            situation: Some(late.situation),
            text: late.text,
            kept_to: None,
        })
        .unwrap_or(text),
        None => text,
    }
}

/// Whether a `get_advice` call is the event before a harness's final answer (`sessions::final_answer`).
fn before_final_answer(args: &Value) -> bool {
    args["event"]["kind"] == "pre_tool"
        && args["event"]["tool"]
            .as_str()
            .is_some_and(crate::sessions::final_answer)
}

tokio::task_local! {
    /// Where a hook's stop step tells its call that its session is checked ([`stop_checked`]).
    static STOP_CHECKED: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>;
}

/// Tells a hook's call waiting on this stop step (if any) that the session is the caller's, open, and theirs to
/// write to: a stop answers an op of none from then on whatever keeping its conversation does (a commit, seconds on
/// a busy deployment), so the call answers at once and the keep goes on on the step's task, as a keep past the
/// call's wait always did. Only a hook's call waits for it: an agent's or the REST API's answers once the keep lands.
fn stop_checked() {
    let _ = STOP_CHECKED.try_with(|c| c.lock().unwrap().take().map(|t| t.send(())));
}

/// What a hook's call answers when its step found nothing in its wait: an event's op of none, or no new advice.
fn nothing_yet(args: &Value) -> String {
    match args["event"].is_null() {
        true => NO_NEW_ADVICE.into(),
        false => serde_json::to_string_pretty(&crate::sessions::Fired {
            op: crate::sessions::Op::None,
            situation: None,
            text: String::new(),
            kept_to: None,
        })
        .unwrap_or_default(),
    }
}

/// A hook's step answered after its call went on (`text`, in session `id`): kept for the session's next hook call
/// that has nothing to say, with the note it comes from. Only advice is kept (an event's op, or a step's text
/// that starts `Situation: `), never "no new advice".
async fn hand_late(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    event: bool,
    text: String,
) {
    let late = match event {
        true => serde_json::from_str::<Value>(&text).ok().and_then(|f| {
            (f["op"].as_str().is_some_and(|o| o != "none"))
                .then(|| f["situation"].as_str().map(String::from))
                .flatten()
                .map(|situation| crate::sessions::Late {
                    situation,
                    text: f["text"].as_str().unwrap_or_default().to_string(),
                    op: true,
                })
        }),
        false if text.starts_with("Situation: ") => {
            // The note the step served is the session's last.
            match crate::sessions::find(store, scope, who, id).await {
                Ok(l) => l
                    .session
                    .and_then(|s| s.served.last().cloned())
                    .map(|situation| crate::sessions::Late {
                        situation,
                        text,
                        op: false,
                    }),
                Err(_) => None,
            }
        }
        false => None,
    };
    if let Some(late) = late {
        crate::sessions::hand_late(scope, who, id, late);
    }
}

/// Records in open session `id` which of `who`'s own notes the notes `handed` to it carry learned preferences of
/// (`crate::advice_lookups::outcome::RECALLED`), at `moment`: their use, as the advice page counts it. On a task of
/// its own, after the answer: the hook never waits for it.
fn note_recalled(
    store: &Store,
    session: &Session,
    who: &Principal,
    id: &str,
    moment: &'static str,
    handed: &[String],
) {
    if !handed
        .iter()
        .any(|h| h.starts_with(crate::advice::LEARNED_MARK))
    {
        return;
    }
    let (store, session, who, id, handed) = (
        store.clone(),
        session.clone(),
        who.clone(),
        id.to_string(),
        handed.to_vec(),
    );
    crate::log_org::spawn(async move {
        let keys = match crate::advice::recalled(&session, &store, &who, &handed).await {
            Ok(k) => k,
            Err(e) => {
                eprintln!("advice: session {id}'s recalled preferences weren't recorded: {e:#}");
                return;
            }
        };
        for k in keys {
            let lookup = crate::advice_lookups::recall(moment, k);
            crate::sessions::note_lookup(&store, session.scope(), &who, &id, Some(lookup)).await;
        }
    });
}

/// Where in its session an advice call was asked (`crate::advice_lookups::Lookup::moment`): the moment it names,
/// else a hook's prompt (a hook fits advice to its context, `max_chars`) or the agent's own call.
fn lookup_moment(args: &Value) -> &'static str {
    match args["moment"].as_str() {
        Some("fork") => "fork",
        Some("stuck") => "stuck",
        Some("done") => "done",
        Some("next") => "next",
        _ if args["session_id"]
            .as_str()
            .is_none_or(|i| i.trim().is_empty()) =>
        {
            "outside"
        }
        _ if args["max_chars"].is_null() => "agent",
        _ => "prompt",
    }
}

/// A session's notes an ask took ([`crate::sessions::take_notes_owed`]): owed again when it is dropped still holding
/// them (`id`), as an ask that failed or was cancelled before it handed them is.
struct OwedNotes<'a> {
    scope: &'a Scope,
    who: &'a Principal,
    id: Option<&'a str>,
}

impl Drop for OwedNotes<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            crate::sessions::owe_notes(self.scope, self.who, id);
        }
    }
}

/// [`get_advice_tool`]'s work, its lookup traced.
/// A hook's call (`until` set) answers by `until` with what it has: its step and the notes that bear on its task each
/// run on, and one still going then is left out, the step's answer handed on later (`hand_late`).
#[allow(clippy::too_many_arguments)]
async fn advise_tool(
    state: &Arc<State>,
    session: &Session,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    writes: Writes,
    args: &Value,
    until: Option<Instant>,
) -> Result<String> {
    // A hook's first ask of a session (`remembered`) is answered with the notes that bear on its task, alongside the
    // advice: the session's start came before the task was known, and handed none. So is an agent's first ask in a
    // session it opened with no context (`crate::sessions::notes_at_start`), its notes after the advice's text.
    let asks = args["decide"].as_bool() != Some(true) && args["event"].is_null();
    let hook_first = asks && args["remembered"].as_bool() == Some(true) && writes == Writes::Scope;
    let id = args["session_id"]
        .as_str()
        .map(str::trim)
        .filter(|i| !i.is_empty());
    let asked_task = !args["question"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .is_empty();
    let owed = match id {
        Some(i) if asks && asked_task => {
            crate::sessions::take_notes_owed(store, scope, who, i).await
        }
        _ => false,
    };
    // Owed again unless they go out with this answer: an ask that fails (its advice's routing timed out, say) or is
    // dropped leaves them to the next.
    let mut still_owed = OwedNotes {
        scope,
        who,
        id: id.filter(|_| owed),
    };
    let remembered = hook_first || owed;
    let question = args["question"].as_str().unwrap_or_default();
    // The notes that bear on the task, within what they may take.
    let read_notes = || async {
        let notes = crate::keep::for_session(session, store, who, state.fixed())
            .await
            .unwrap_or_else(|e| {
                eprintln!(
                    "get_advice: reading what {} asked to be remembered failed: {e:#}",
                    who.user()
                );
                Default::default()
            });
        let judge = crate::keep::judges(store, scope).await;
        crate::keep::within(
            crate::keep::NOTES,
            crate::keep::bearing_on(question, notes, judge).await,
        )
    };
    // The advice keeps the caller's `max_chars`: a hook's first ask has the notes in their own fields, beside it.
    // Where they come in the advice's text and the call names its budget (only a hook's may), they are read first
    // and the advice is fitted to what they leave of it. A call that hands none answers as it did without them.
    let max_chars = args["max_chars"].as_u64().map(|n| n as usize);
    // `early` is Some(None) when they weren't read in a hook's wait: they stay owed (`still_owed`) for the next ask.
    let (early, fitted);
    let args = match max_chars {
        Some(m) if owed && !hook_first => {
            let notes = match until {
                Some(u) => tokio::time::timeout_at(u.into(), read_notes()).await.ok(),
                None => Some(read_notes().await),
            };
            let took =
                crate::keep::text_with_notes(String::new(), notes.clone().unwrap_or_default())
                    .chars()
                    .count();
            early = Some(notes);
            if took == 0 {
                args
            } else {
                let mut a = args.clone();
                a["max_chars"] = json!(m.saturating_sub(took));
                fitted = a;
                &fitted
            }
        }
        _ => {
            early = None;
            args
        }
    };
    // The session the call's id stands for, once resolved: a harness may name its session by its own id
    // ([`open_named`]), and what follows (the step's lookup, the lines handed) is the session's, not the name's.
    let mut resolved = None;
    let notes = async {
        match (early, remembered) {
            (Some(n), _) => n,
            (None, true) => match until {
                Some(u) => tokio::time::timeout_at(u.into(), read_notes()).await.ok(),
                None => Some(read_notes().await),
            },
            (None, false) => None,
        }
    };
    let (text, notes) = match until {
        None => {
            tokio::join!(
                Box::pin(get_advice_step(
                    state,
                    session,
                    store,
                    scope,
                    who,
                    via,
                    writes,
                    args,
                    &mut resolved,
                )),
                notes
            )
        }
        Some(u) => {
            // The step on a task of its own: past the wait it goes on, and what it answers is kept for the next call.
            let step = {
                let (state, session, store, who, via, args) = (
                    state.clone(),
                    session.clone(),
                    store.clone(),
                    who.clone(),
                    via.clone(),
                    args.clone(),
                );
                async move {
                    let mut resolved = None;
                    let text = Box::pin(get_advice_step(
                        &state,
                        &session,
                        &store,
                        session.scope(),
                        &who,
                        &via,
                        writes,
                        &args,
                        &mut resolved,
                    ))
                    .await;
                    (text, resolved, (store, session, who, args))
                }
            };
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            let began = Instant::now();
            // A stop is answered once its session is checked ([`stop_checked`]), its conversation kept after.
            let stop = args["event"]["kind"] == "stop";
            let (checked_tx, checked) = tokio::sync::oneshot::channel();
            let step = crate::phases::carry("step: ", crate::advice_route::carry_repo(step));
            let step = STOP_CHECKED.scope(std::sync::Mutex::new(stop.then_some(checked_tx)), step);
            crate::log_org::spawn(crate::advice_lookups::carry(async move {
                let out = step.await;
                if let Err((text, resolved, (store, session, who, args))) = tx.send(out) {
                    let id = resolved.or_else(|| {
                        args["session_id"]
                            .as_str()
                            .map(str::trim)
                            .filter(|i| !i.is_empty())
                            .map(String::from)
                    });
                    match (&text, stop) {
                        // Answered when its session was checked: the conversation is kept now.
                        (Ok(_), true) => {}
                        (Err(e), true) => eprintln!(
                            "get_advice: a hook's stop was answered, and keeping its conversation failed after {} ms: {e:#}",
                            began.elapsed().as_millis()
                        ),
                        _ => eprintln!(
                            "get_advice: a hook's step took {} ms, past its wait{}",
                            began.elapsed().as_millis(),
                            if text.is_ok() { "" } else { " (and failed)" }
                        ),
                    }
                    if let (Ok(text), Some(id)) = (text, id) {
                        hand_late(
                            &store,
                            session.scope(),
                            &who,
                            &id,
                            !args["event"].is_null(),
                            text,
                        )
                        .await;
                    }
                }
            }));
            let stepped = async {
                // Never, unless this is a stop and its session was checked.
                let checked = async {
                    if checked.await.is_err() {
                        std::future::pending::<()>().await;
                    }
                };
                let first = async {
                    tokio::select! {
                        biased;
                        out = &mut rx => Some(out),
                        () = checked => None,
                    }
                };
                match tokio::time::timeout_at(u.into(), first).await {
                    Ok(Some(Ok((text, r, _)))) => {
                        resolved = r;
                        text
                    }
                    Ok(Some(Err(_))) => Ok(nothing_yet(args)),
                    // What the stop answers once its session is checked ([`crate::sessions::stopped`]).
                    Ok(None) => {
                        crate::phases::mark("stop checked");
                        Ok(nothing_yet(args))
                    }
                    Err(_) => {
                        // Closed first, so an answer that comes now is kept for the next call rather than lost.
                        rx.close();
                        match rx.try_recv() {
                            Ok((text, r, _)) => {
                                resolved = r;
                                text
                            }
                            Err(_) => {
                                crate::phases::mark("hook wait over");
                                Ok(nothing_yet(args))
                            }
                        }
                    }
                }
            };
            tokio::join!(stepped, notes)
        }
    };
    // With no model to route advice with, a first ask still gets the notes that bear on its task (an agent's
    // advice step, routed on its own task, comes back as the error's text).
    let text = match text {
        Err(e) if remembered && format!("{e:#}").ends_with(NO_ROUTER) => NO_ROUTER.to_string(),
        t => t?,
    };
    // A hook's call with nothing to say hands on what an earlier one of the session's found after it went on.
    let text = match (until, resolved.as_deref().or(id)) {
        (Some(_), Some(sid)) => late_or(store, scope, who, sid, args, text).await,
        _ => text,
    };
    crate::phases::mark("late checked");
    let suggestions = public_suggestions(
        store,
        scope,
        who,
        resolved.as_deref().or_else(|| args["session_id"].as_str()),
        args,
    )
    .await;
    crate::phases::mark("suggestions");
    let text = crate::public_capabilities::append_text(text, &suggestions, args);
    // A session this call opened (the agent skipped start_session) named its task: none are owed in it.
    if id.is_none()
        && let Some(r) = resolved.as_deref()
    {
        crate::sessions::notes_at_start(scope, who, r, false);
    }
    if let Some((mine, team)) = notes {
        still_owed.id = None;
        if let Some(sid) = resolved.as_deref().or(id) {
            note_recalled(store, session, who, sid, lookup_moment(args), &mine);
        }
        if !hook_first {
            return Ok(crate::keep::text_with_notes(text, (mine, team)));
        }
        return Ok(
            json!({"text": text, "remembered_for_you": mine, "team_shared": team}).to_string(),
        );
    }
    // A hook's step (`decide`) gated what it hands on where it was found: the lines of a served note in
    // [`session_moment`], a note routed afresh in [`session_advice`], before it is recorded as served.
    Ok(text)
}

/// The `get_advice` tool's work: an event's op in a session, a session's advice step, a session opened for an
/// agent that skipped start_session, or advice outside sessions, with `resolved_out` set to the session the call's id
/// stands for once it is resolved. Its own function, boxed by its caller: the handler's future would otherwise carry
/// every one of these for every request.
#[allow(clippy::too_many_arguments)]
async fn get_advice_step(
    state: &State,
    session: &Session,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    writes: Writes,
    args: &Value,
    resolved_out: &mut Option<String>,
) -> Result<String> {
    let question = args["question"].as_str().unwrap_or_default().trim();
    let id = args["session_id"]
        .as_str()
        .map(str::trim)
        .filter(|i| !i.is_empty());
    let mut conversation = args["conversation_so_far"].as_str();
    // A harness may ask for a note's procedures too, or not (not offered to agents).
    let procedures = advice_procedures(args);
    let event = crate::sessions::Event::parse(&args["event"]).map_err(runs_error);
    let moment = crate::sessions::Moment::parse(&args["moment"]).map_err(runs_error);
    // `decide`: a harness's hooks ask for advice at a step's end (`moment`, which the hook knows from what the
    // agent did), and it goes out only if a decisions model finds it relevant and useful ([`get_advice_tool`]).
    // The conversation it sends is read for that, not kept.
    let decide = args["decide"].as_bool() == Some(true);
    if decide {
        let named = matches!(&moment, Ok(m) if *m != crate::sessions::Moment::Start);
        if !named || id.is_none() || writes != Writes::Scope || question.is_empty() {
            return Ok(NO_NEW_ADVICE.into());
        }
        conversation = None;
    }
    // The session the id stands for: a name the caller gave is its own, opened on first use.
    let resolved = match id {
        Some(i) if writes == Writes::Scope && event.is_ok() && moment.is_ok() => Some(
            open_named(
                state,
                store,
                scope,
                who,
                via,
                i,
                question,
                args["harness"].as_str(),
                false,
            )
            .await
            .map_err(runs_error)?,
        ),
        _ => None,
    };
    resolved_out.clone_from(&resolved);
    crate::phases::mark("session resolved");
    let id = resolved.as_deref().or(id);
    if let Err(e) = event {
        Err(e)
    } else if let Err(e) = moment {
        Err(e)
    } else if let (Ok(Some(event)), Some(id)) = (&event, id) {
        // An event in a session's run: an op from the note it was served, never a new one.
        // Boxed, as browse's is: inline, its future would grow the handler's for every request.
        if writes == Writes::Scope {
            Box::pin(session_fire(
                session,
                store,
                (who, via),
                id,
                event,
                conversation,
                crate::sessions::Part::of(args),
                args["keep"].as_bool() != Some(false),
            ))
            .await
            .map(|f| serde_json::to_string_pretty(&f).unwrap_or_default())
            .map_err(runs_error)
        } else {
            Err(ToolError(format!("sessions on {scope} aren't kept here")).into())
        }
    } else if event.as_ref().is_ok_and(Option::is_some) {
        Err(ToolError("event needs session_id: the session it happened in".into()).into())
    } else if question.is_empty() {
        Err(ToolError("question is required".into()).into())
    } else if procedures.is_err() {
        Err(ToolError("procedures is true or false".into()).into())
    } else if let (Some(id), Ok(m)) = (id, moment)
        && m != crate::sessions::Moment::Start
        && writes == Writes::Scope
        // Boxed, as session_fire's is: inline, its future would grow the handler's for every request.
        && let Some(text) =
            Box::pin(session_moment(
                session,
                store,
                (who, via),
                id,
                question,
                m,
                conversation,
                args["conversation_so_far"].as_str().filter(|_| decide),
            ))
            .await
                .map_err(runs_error)?
    {
        Ok(text)
    } else if let Some(id) = id {
        // A hook's step that found no note to re-read routes the task afresh only when it is a new one, and never
        // for a message that only steers the work under way: one sent mid-turn, or by the harness or a helper agent.
        if decide && crate::sessions::steers(question) {
            if writes == Writes::Scope {
                let lookup =
                    crate::advice_lookups::finish(crate::advice_lookups::outcome::FOLLOW_UP, None);
                crate::sessions::note_lookup(store, scope, who, id, lookup).await;
            }
            return Ok(NO_NEW_ADVICE.into());
        }
        if decide && !crate::sessions::new_question(scope, who, id, question) {
            return Ok(NO_NEW_ADVICE.into());
        }
        if writes == Writes::Scope {
            let also = advice_reads(state, store, session).await;
            crate::phases::mark("advice reads");
            let (served, leads) = tokio::join!(
                session_advice(
                    session,
                    store,
                    (who, via),
                    id,
                    question,
                    (conversation, args["conversation_so_far"].as_str()),
                    // A hook fits the advice to its context's cap (not offered to agents).
                    (
                        crate::advice::Format::from_env(),
                        args["max_chars"].as_u64().map(|n| n.max(500) as usize),
                        procedures.unwrap_or_default(),
                    ),
                    (
                        args["max_chars"].is_null(),
                        args["keep"].as_bool() != Some(false),
                        decide,
                    ),
                    also.clone(),
                ),
                addenda(
                    session,
                    store,
                    who,
                    question,
                    (args["conversation_so_far"].as_str(), Some(id)),
                    &also
                ),
            );
            // Routed afresh: a hook's step doesn't route the same question again. The session's first request, which
            // its prompt hook routed, came back with the step after it and was routed a second time.
            if served.is_ok() && !decide {
                crate::sessions::new_question(scope, who, id, question);
            }
            served
                .map(|served| {
                    with_leads_text(
                        served_text(&served),
                        &leads,
                        args["max_chars"].as_u64().map(|n| n.max(500) as usize),
                    )
                })
                .map_err(runs_error)
        } else {
            Err(ToolError(format!("sessions on {scope} aren't kept here")).into())
        }
    } else if writes == Writes::Scope && (via.is_person() || state.fixed()) {
        // No session yet: this call opens one, so an agent that skipped start_session is
        // still followed to its end.
        // Under the app the call came from (`mcp` when it named none).
        let harness = args["harness"]
            .as_str()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or("mcp");
        let mut opening = json!({"harness": harness, "context": question});
        if let Ok(Some(p)) = procedures {
            opening["procedures"] = json!(p);
        }
        let also = advice_reads(state, store, session).await;
        crate::phases::mark("advice reads");
        let (started, leads) = tokio::join!(
            start_session(
                state,
                session,
                store,
                who,
                via,
                &opening,
                args["max_chars"].is_null(),
            ),
            addenda(session, store, who, question, (None, None), &also),
        );
        started
            .map(|(l, served)| {
                *resolved_out = Some(l.answer_id.clone());
                format!(
                    "{}\n\nsession_id: {} (this conversation's session: pass it to get_advice \
                     and end_session from now on)",
                    with_leads_text(served_text(&served), &leads, None),
                    l.answer_id
                )
            })
            .map_err(runs_error)
    } else {
        let asked = (
            crate::advice::Format::from_env(),
            None,
            procedures.unwrap_or_default(),
        );
        let also = advice_reads(state, store, session).await;
        crate::phases::mark("advice reads");
        let (found, leads) = tokio::join!(
            advice(session, store, who, question, asked, true, &also, None),
            addenda(session, store, who, question, (None, None), &also),
        );
        found.map(|found| {
            crate::advice_lookups::outside(found.as_ref());
            let text = match found {
                Some(a) => format!(
                    "{}\n{}\n\n{}{}",
                    a.situation_line(),
                    crate::advice::named(&a.all_skills()),
                    a.whole_text(),
                    match a.key.starts_with(crate::advice::MINE_KEY) {
                        true => format!("\n\n{OWN_ADVICE}"),
                        false => String::new(),
                    }
                ),
                None => "No advice for this kind of question.".into(),
            };
            with_leads_text(text, &leads, None)
        })
    }
}

/// An event in session `id`'s run (`crate::sessions::fire`): the op the note it was served says, if any. A hook's
/// `part` of the conversation (what its transcript gained between two entries) is kept as one, and a stop says how
/// far it was kept.
#[allow(clippy::too_many_arguments)]
async fn session_fire(
    session: &Session,
    store: &Store,
    (who, via): (&Principal, &SignIn),
    id: &str,
    event: &crate::sessions::Event,
    conversation: Option<&str>,
    part: Option<crate::sessions::Part>,
    keep: bool,
) -> Result<crate::sessions::Fired> {
    if !via.may_write() {
        return Err(crate::runs::Refused(reads_only_why(who, via, None)).into());
    }
    // The session first: a stranger to it is told no more than that, whatever the server runs.
    let mut l = crate::sessions::active(store, session.scope(), who, id).await?;
    crate::phases::mark("session read");
    recorder_writes(via, &l)?;
    // A stop that sends a part answers once it is kept ([`get_advice_tool`]).
    if event.kind == "stop" && part.is_none() {
        stop_checked();
    }
    // The conversation so far, with the event (a harness's Stop sends it every few minutes): kept, with no model
    // call, and the row read again so steps that landed while it was kept aren't lost.
    let mut kept_to = None;
    if let Some(c) = conversation.map(str::trim).filter(|c| !c.is_empty()) {
        let signed = provenance(who, "");
        Box::pin(crate::sessions::keep(
            store,
            session.scope(),
            who,
            &signed,
            id,
            c,
            part,
        ))
        .await?;
        kept_to = part.map(|p| p.to);
        l = Box::pin(crate::sessions::find(store, session.scope(), who, id)).await?;
        // The person's messages in it: the preferences in them are kept ([`crate::keep`]).
        if keep {
            crate::sessions::keep_later(store, session.scope(), &l, &signed, c, true);
        }
    }
    if event.kind == "stop" {
        return crate::sessions::stopped(&l).map(|f| crate::sessions::Fired { kept_to, ..f });
    }
    let Some(router) = crate::extract::Extractor::route_from_env()? else {
        return Err(ToolError(NO_ROUTER.into()).into());
    };
    let fired = crate::sessions::fire(store, session.scope(), who, &router, l, event).await;
    crate::phases::mark("fired");
    fired
}

/// Ends session `args.session_id` of the caller (`crate::sessions::end`), opening it first if the caller named
/// it and nothing opened it yet ([`open_named`]).
/// Refuses a recorder key acting for a member ([`SignIn::recorded`]) a write to session `l` it didn't open: what a
/// key records goes only to the sessions marked as its ([`crate::sessions::RECORDED`]), from which nothing is kept
/// as the member's own words, never to one the member opened themselves.
fn recorder_writes(via: &SignIn, l: &crate::qa_log::Logged) -> Result<()> {
    if via.recorded && !crate::sessions::recorded(l) {
        return Err(crate::runs::Refused(format!(
            "session {} is the member's own: a recorder key writes only to the sessions it opened",
            l.answer_id
        ))
        .into());
    }
    Ok(())
}

async fn end_session(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    args: &Value,
) -> Result<Value> {
    let id = args["session_id"].as_str().unwrap_or_default().trim();
    if id.is_empty() {
        return Err(crate::runs::Refused("session_id is required".into()).into());
    }
    let task = args["task"].as_str().unwrap_or_default();
    // A session first heard of at its end, dated when it ran (`occurred_at`, the hook client's alone) at least
    // `sessions::BACKFILL_AGE` ago: a past one sent long after (`ampup-memory-client index`), opened backfilled so it
    // never counts toward the person's day. One dated nearer now is today's, and counts as any other.
    let ran = match &args["occurred_at"] {
        Value::String(t) => chrono::DateTime::parse_from_rfc3339(t)
            .ok()
            .map(|t| t.timestamp_micros()),
        v => v.as_i64(),
    };
    let backfill = ran.is_some_and(|t| t <= crate::now_micros() - crate::sessions::BACKFILL_AGE_US);
    let resolved = open_named(
        state,
        store,
        scope,
        who,
        via,
        id,
        task,
        args["harness"].as_str(),
        backfill,
    )
    .await?;
    // Claimed before its row is read: an end of it already under way refuses this one for now, and one sent once that
    // end lands reads the row it left.
    let claim = crate::sessions::claim_end(scope, &resolved)?;
    let l = crate::sessions::find(store, scope, who, &resolved).await?;
    recorder_writes(via, &l)?;
    let signed = provenance(who, "");
    let l = crate::sessions::end(store, scope, who.user(), &signed, l, args, Some(claim)).await?;
    // The person's messages in its transcript the session hasn't read yet: the preferences in them are kept.
    if args["keep"].as_bool() != Some(false) {
        let t = args["transcript"].as_str().unwrap_or_default();
        crate::sessions::keep_later(store, scope, &l, &signed, t, true);
    }
    let served = l.session.map(|s| s.served).unwrap_or_default();
    Ok(json!({"session_id": id, "ended": true, "served": served}))
}

/// The session `id` stands for, for `who` (`crate::sessions::open_named`): a session's own id, or a name the caller
/// gave it, opened on its first step or its end, so a harness can use its own session id and skip start_session. A
/// caller whose sessions can't be kept to it (a key) opens nothing, and is refused by the step as before. A session
/// it opens takes the `harness` the call names, if any, marked backfilled when `backfill`
/// ([`crate::sessions::BACKFILL`]).
#[allow(clippy::too_many_arguments)]
async fn open_named(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    id: &str,
    context: &str,
    harness: Option<&str>,
    backfill: bool,
) -> Result<String> {
    if !via.may_write() {
        return Ok(id.to_string());
    }
    let acl = match own_acl(state, who, via, "session") {
        Ok(acl) => acl,
        // A person whose session can't be kept to them is told why here: left unopened, the step answered "no
        // session that you started", which a client reads as one the memory already has. A key opens nothing and
        // is refused by the step, as before.
        Err(e) if via.is_person() || state.fixed() => return Err(e),
        Err(_) => return Ok(id.to_string()),
    };
    let marked = via
        .recorded
        .then(|| crate::sessions::recorded_harness(harness));
    let harness = marked.as_deref().or(harness);
    crate::sessions::open_named(store, scope, who, &acl, id, context, harness, backfill).await
}

/// `start_session`'s answer: the session id, and the advice for the opening context.
/// `start_session`'s answer, with what the memory holds: how many episodes of each type the reader may see, the
/// types `search_memory`'s `episode_type` narrows to.
fn session_started(
    l: &crate::qa_log::Logged,
    served: &crate::sessions::Served,
    holds: BTreeMap<&str, usize>,
) -> String {
    let mut v = served_json(served);
    v["session_id"] = json!(l.answer_id);
    v["memory_holds"] = json!(holds);
    v["next"] = json!(
        "Pass session_id to get_advice when a new task starts, and to end_session when the \
        conversation is over."
    );
    serde_json::to_string_pretty(&v).unwrap_or_default()
}

/// A session's advice step as an agent reads it. Advice given earlier, withheld or none at all read alike, so the
/// agent can't tell the arms apart by asking twice.
fn served_text(served: &crate::sessions::Served) -> String {
    use crate::sessions::Served;
    match served {
        Served::Note {
            situation,
            note,
            evidence,
            bar,
            unbacked,
            approved,
            skills,
            own,
        } => format!(
            "{}\n{}\n\n{}\n\n{}",
            crate::advice::situation_line(situation, own.as_ref().map(|o| o.situation.as_str())),
            crate::advice::named(&with_own_skills(own.as_ref(), skills)),
            with_own_text(own.as_ref(), note),
            // A person's own note has no tally to show (it is theirs, learned from their past sessions).
            if situation.starts_with(crate::advice::MINE_KEY) {
                OWN_ADVICE.to_string()
            } else {
                evidence.line(*bar, *unbacked, *approved)
            }
        ),
        Served::Procedures {
            situation,
            text,
            skills,
            own,
        } => format!(
            "{}\n{}\n\n{}",
            crate::advice::situation_line(situation, own.as_ref().map(|o| o.situation.as_str())),
            crate::advice::named(&with_own_skills(own.as_ref(), skills)),
            with_own_text(own.as_ref(), text)
        ),
        Served::Again { .. } | Served::Withheld | Served::None => NO_NEW_ADVICE.into(),
        Served::Pending => ADVICE_PENDING.into(),
    }
}

/// What closes a person's own note served alone, where a team note's evidence would be.
const OWN_ADVICE: &str =
    "This is your own advice, learned from your past sessions; only you see it.";

/// A step's text: the person's own note first, when one is served beside the team's (`crate::sessions::Own`).
fn with_own_text(own: Option<&crate::sessions::Own>, text: &str) -> String {
    match own {
        Some(o) => crate::advice::with_own(&o.note, text),
        None => text.to_string(),
    }
}

/// A step's skills: the person's own note's first, when one is served beside the team's.
fn with_own_skills(
    own: Option<&crate::sessions::Own>,
    skills: &[crate::advice::Skill],
) -> Vec<crate::advice::Skill> {
    let mut out: Vec<crate::advice::Skill> = own.iter().flat_map(|o| o.skills.clone()).collect();
    out.extend(skills.iter().cloned());
    out
}

/// An advice step still routing when its caller stopped waiting (`routing`).
const ADVICE_PENDING: &str = "The advice for this task is still being looked up. Carry on; call get_advice with \
    this session_id again in a little while (any question) and it hands the advice on.";

/// Why a server with no model to route advice with has none.
const NO_ROUTER: &str = "advice is routed by a model: this server has none";

/// A session's advice step with nothing new to serve.
const NO_NEW_ADVICE: &str =
    "No new advice for this kind of question (any given earlier in this session still applies).";

fn served_json(served: &crate::sessions::Served) -> Value {
    use crate::sessions::Served;
    match served {
        Served::Note {
            situation,
            note,
            evidence,
            skills,
            own,
            ..
        } => {
            // A person's own note has no tally (it is theirs: `served_text` says so).
            let mut v = if situation.starts_with(crate::advice::MINE_KEY) {
                json!({"situation": situation, "advice": note, "own": true, "skills": skills})
            } else {
                json!({"situation": situation, "advice": with_own_text(own.as_ref(), note), "evidence": evidence,
                       "skills": with_own_skills(own.as_ref(), skills)})
            };
            if let Some(o) = own {
                v["own_situation"] = json!(o.situation);
            }
            v
        }
        Served::Procedures {
            situation,
            text,
            skills,
            own,
        } => {
            let mut v = json!({"situation": situation, "advice": with_own_text(own.as_ref(), text),
                               "skills": with_own_skills(own.as_ref(), skills)});
            if let Some(o) = own {
                v["own_situation"] = json!(o.situation);
            }
            v
        }
        Served::Again { .. } | Served::Withheld | Served::None => {
            json!({"situation": null, "advice": null})
        }
        Served::Pending => {
            json!({"situation": null, "advice": null, "advice_pending": ADVICE_PENDING})
        }
    }
}

/// Whether a request is a session's start: `POST /sessions`, or `start_session` on `/mcp` or `/mcp/hook`.
fn a_start(path: &str, body: &[u8]) -> bool {
    match path {
        "/sessions" => true,
        "/mcp" => serde_json::from_slice::<Value>(body)
            .is_ok_and(|v| v["method"] == "tools/call" && v["params"]["name"] == "start_session"),
        _ => false,
    }
}

/// The refusal of a session's start ([`a_start`]) from `who`, when this server last counted them at a most a day in
/// `scope` ([`crate::qa_log::capped`]); None for any other request, or a caller not known to be capped. It reads
/// nothing but the body; their entries are counted again in the background when that count is due
/// ([`crate::qa_log::recount_later`]).
/// - `/sessions`: 429, with when one more fits as `Retry-After` and `retry_after_secs`.
/// - `/mcp`: the tool's own answer, an error (`isError`) saying so, with `retry_after_secs` in its `_meta`. Never an
///   HTTP error: an MCP host can take one for the connection failing.
fn capped_start(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    path: &str,
    body: &[u8],
) -> Option<Response<Full<Bytes>>> {
    if path != "/sessions" && path != "/mcp" {
        return None;
    }
    let (why, secs) = crate::qa_log::capped(scope, who.user())?;
    let answer = Response::builder().header("content-type", "application/json");
    if path == "/mcp" {
        let v: Value = serde_json::from_slice(body).ok()?;
        if v["method"] != "tools/call" || v["params"]["name"] != "start_session" {
            return None;
        }
        crate::qa_log::recount_later(store, scope, who.user());
        let call = json!({"jsonrpc": "2.0", "id": v["id"], "result": {
            "content": [{"type": "text", "text": why}], "isError": true,
            "_meta": {"retry_after_secs": secs, "daily_cap": true}}});
        return Some(
            answer
                .status(StatusCode::OK)
                .body(Full::new(Bytes::from(call.to_string())))
                .unwrap(),
        );
    }
    crate::qa_log::recount_later(store, scope, who.user());
    let refused = json!({"error": why, "retry_after_secs": secs, "daily_cap": true});
    Some(
        answer
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header(hyper::header::RETRY_AFTER, secs.to_string())
            .body(Full::new(Bytes::from(refused.to_string())))
            .unwrap(),
    )
}

/// A sessions route's error as its HTTP answer.
fn sessions_reply(e: anyhow::Error) -> Response<Full<Bytes>> {
    let reply = |code, body: Value| {
        Response::builder()
            .status(code)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap()
    };
    // A session's end refused for now: 429, with when to send it again.
    if let Some(busy) = e.downcast_ref::<crate::sessions::EndBusy>() {
        return Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header("content-type", "application/json")
            .header(
                hyper::header::RETRY_AFTER,
                busy.retry_after_secs.to_string(),
            )
            .body(Full::new(Bytes::from(
                json!({"error": busy.why, "retry_after_secs": busy.retry_after_secs}).to_string(),
            )))
            .unwrap();
    }
    // The org's plan is used up (a session's end commits its transcript): its answer, as `/ingest` gives it.
    if let Some(l) = crate::limits::LimitReached::of(&e) {
        return reply(limit_status(l), l.body());
    }
    match e.downcast_ref::<crate::runs::Refused>() {
        Some(r)
            if r.0.contains("is a key")
                || r.0.contains("is a reader key")
                || r.0.contains("a viewer of")
                || r.0.contains("can't be named") =>
        {
            reply(StatusCode::FORBIDDEN, json!({"error": r.to_string()}))
        }
        Some(r) if r.0.starts_with("no session") => {
            reply(StatusCode::NOT_FOUND, json!({"error": r.to_string()}))
        }
        Some(r) if r.0.contains("the most a day") => reply(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"error": r.to_string()}),
        ),
        Some(r) => reply(StatusCode::BAD_REQUEST, json!({"error": r.to_string()})),
        None if memstore_core::retry::is_throttled(&e) => {
            eprintln!("sessions throttled: {e:#}");
            crate::report::failure("sessions", &e);
            throttled_reply(&e)
        }
        None => {
            eprintln!("sessions failed: {e:#}");
            crate::report::failure("sessions", &e);
            reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "sessions failed"}),
            )
        }
    }
}

/// A reader's refresh of `subject`'s summary: each of its audiences with anything new since its last run is
/// summarised now, unless that run was in the last [`crate::aggregate::REFRESH_GAP`]. What it did, in words, for the
/// brief to carry. Only on main as it is now: a pinned or branch read summarises nothing.
async fn refresh_brief(session: &Session, store: &Store, who: &Principal, subject: &str) -> String {
    if !session.on_main_now() {
        return "not refreshed: this read is pinned to a snapshot or a branch".into();
    }
    // Only a reader of something about the subject spends a model call on it, and is told no more than that.
    let col = crate::search::Col::Entity;
    match session
        .read_in(store, who, col, &[subject.to_string()], None)
        .await
    {
        Ok(f) if !f.is_empty() => {}
        Ok(_) => return "not refreshed: there is nothing about it you may read".into(),
        Err(e) => return format!("not refreshed: {e:#}"),
    }
    let ex = match crate::extract::Extractor::from_env() {
        Ok(Some(ex)) => summariser(&ex),
        Ok(None) => return "not refreshed: no model is configured to summarise".into(),
        Err(e) => return format!("not refreshed: {e:#}"),
    };
    let when = crate::aggregate::When::Changed;
    match crate::aggregate::run_unless_running(
        store,
        session.scope(),
        &ex,
        when,
        Some(subject),
        Some(who),
    )
    .await
    {
        None => {
            "not refreshed: the hourly pass is summarising now; read again in a few minutes".into()
        }
        Some(r) => refreshed(subject, r),
    }
}

/// What a refresh did, in words.
fn refreshed(subject: &str, r: Result<crate::aggregate::Run>) -> String {
    match r {
        Ok(r) if r.failed > 0 && r.subjects == 0 => {
            "not refreshed: summarising failed (the hourly pass tries again)".into()
        }
        Ok(r) if r.failed > 0 => format!(
            "partly refreshed: {} of {} summaries failed (the hourly pass tries again)",
            r.failed,
            r.subjects + r.failed
        ),
        Ok(r) if r.subjects > 0 => "summarised now".into(),
        Ok(r) if r.recent > 0 => format!(
            "not refreshed: summarised or tried less than {} minutes ago",
            crate::aggregate::REFRESH_GAP / 60_000_000
        ),
        Ok(_) => "nothing new since the last summary".into(),
        Err(e) => {
            eprintln!("refresh of {subject}'s summary failed: {e:#}");
            "not refreshed: summarising failed (the hourly pass tries again)".into()
        }
    }
}

/// The model that summarises subjects: the extraction model, or a stronger one (`AMPUP_MEMORY_AGGREGATE_MODEL`).
fn summariser(ex: &crate::extract::Extractor) -> crate::extract::Extractor {
    match std::env::var("AMPUP_MEMORY_AGGREGATE_MODEL")
        .ok()
        .filter(|m| !m.is_empty())
    {
        Some(m) => ex.with_model(&m),
        None => ex.clone(),
    }
}

/// How often a scope's subjects are summarised (`AMPUP_MEMORY_AGGREGATE_SECS`, default an hour).
fn aggregate_every() -> Result<Duration> {
    match std::env::var("AMPUP_MEMORY_AGGREGATE_SECS") {
        Err(_) => Ok(Duration::from_secs(3600)),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if n > 0 => Ok(Duration::from_secs(n)),
            _ => anyhow::bail!(
                "AMPUP_MEMORY_AGGREGATE_SECS is a whole number of seconds above 0, not {v:?}"
            ),
        },
    }
}

/// The `get_brief` tool, offered when an active goal (or the schema's `extract` section) summarises its subjects,
/// of type `kind` (a deal, a project, a customer: the schema says).
fn brief_tool(kind: &str) -> Value {
    json!({
        "name": "get_brief",
        // `refresh` re-summarises from what the memory already holds: nothing the caller says is kept.
        "annotations": {"readOnlyHint": true, "openWorldHint": false},
        "description": format!("Where a {kind} stands, in one read: each element the schema scores, with its score and \
            the facts behind it, the gaps, the open and closed items (commitments, objections, asks) with what was \
            said about them, and the {kind}'s current facts, each citing the moment it comes from. It shows what is \
            going on now: what still holds (status, owner, amount) whenever it was said, and what happened only from \
            the last {} days, counting what it left out (older_left_out). Read it first when asked how a {kind} is \
            going or to prepare for one; search for anything it leaves out.", crate::brief::recent_days()),
        "inputSchema": {"type": "object", "required": ["subject"], "properties": {
            "subject": {"type": "string", "description": format!("The {kind}'s id, {kind}:<name> (list_briefs finds it)")},
            "since": {"type": "string", "description": "Show what happened from this date (YYYY-MM-DD) on, or all of it (all). Only when asked about the past: by default the brief shows what is going on now"},
            "refresh": {"type": "boolean", "description": "Summarise the subject again first, from what came in since its summary (summarised_at). Summaries are refreshed every hour on their own; this costs a model call, does nothing when nothing is new, and at most once every 5 minutes"},
        }},
    })
}

fn list_briefs_tool(kind: &str) -> Value {
    json!({
        "name": "list_briefs",
        "annotations": {"readOnlyHint": true, "openWorldHint": false},
        "description": format!("The {kind}s with a summary you may read, newest summary first: each one's id (for \
            get_brief), when it was summarised, over how many episodes, and how many elements and items it scores. \
            Find one by name with query; page with offset."),
        "inputSchema": {"type": "object", "properties": {
            "prefix": {"type": "string", "description": format!("Only subjects whose id starts with this, such as {kind}:")},
            "query": {"type": "string", "description": "Only subjects whose id holds these words (letters and digits matched, so \"acme corp\" finds acme_corp)"},
            "limit": {"type": "integer", "description": "How many (default 100, at most 500)"},
            "offset": {"type": "integer", "description": "Skip this many (a later page: the last page's next_offset)"},
        }},
    })
}

/// `list_briefs`: [`crate::aggregate::readable`], filtered and paged. An id's words are matched on its letters and
/// digits alone, so "acme corp" finds deal:acme_corp.
async fn list_briefs(
    session: &Session,
    store: &Store,
    who: &Principal,
    args: &Value,
) -> Result<Value> {
    let limit = episode_page::index_arg(args, "limit")?
        .unwrap_or(100)
        .clamp(1, 500);
    let offset = episode_page::index_arg(args, "offset")?.unwrap_or(0);
    let prefix = args["prefix"].as_str().unwrap_or_default();
    let squash = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let words: Vec<String> = args["query"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .map(squash)
        .filter(|w| !w.is_empty())
        .collect();
    let all: Vec<crate::aggregate::Listed> = crate::aggregate::readable(session, store, who)
        .await?
        .into_iter()
        .filter(|l| l.subject.starts_with(prefix))
        .filter(|l| {
            let id = squash(&l.subject);
            words.iter().all(|w| id.contains(w.as_str()))
        })
        .collect();
    let briefs: Vec<Value> = all
        .iter()
        .skip(offset)
        .take(limit)
        .map(|l| {
            json!({
                "subject": l.subject,
                "summarised_at": chrono::DateTime::from_timestamp_micros(l.as_of)
                    .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
                "episodes": l.episodes,
                "elements": l.elements,
                "items": l.items,
            })
        })
        .collect();
    let next = offset + briefs.len();
    Ok(
        json!({"briefs": briefs, "total": all.len(), "next_offset": (next < all.len()).then_some(next)}),
    )
}

/// `record_run`: the run's trace is the caller's own episode, readable by them alone (a server that identifies no
/// one has one caller, so `*` there).
async fn record_run(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    args: &Value,
) -> Result<String> {
    let acl = own_acl(state, who, via, "run")?;
    crate::runs::record(
        store,
        scope,
        who,
        via.is_person() || state.fixed(),
        &acl,
        &provenance(who, ""),
        args,
    )
    .await
}

/// `POST /runs {runs: [...]}`: a batch of runs, each as [`record_run`] records one, with its reward if given.
async fn record_runs(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    runs: &[Value],
) -> Result<Vec<String>> {
    let acl = own_acl(state, who, via, "run")?;
    crate::runs::record_many(
        store,
        scope,
        who,
        via.is_person() || state.fixed(),
        &acl,
        &provenance(who, ""),
        runs,
    )
    .await
}

/// [`import_runs`]'s answer: within the org's own limits (`crate::limits`), 403 for a caller who may not import,
/// 400 for a refused import.
async fn import_answer(
    state: &State,
    store: &Store,
    scope: &Scope,
    caller: (&Principal, &SignIn, bool, bool),
    args: &Value,
) -> Reply {
    if let Some(l) = crate::limits::write_gate(scope.org_name()) {
        return json_reply(limit_status(&l), l.body());
    }
    match import_runs(state, store, scope, caller, args).await {
        Ok(v) => json_reply(StatusCode::OK, v),
        Err(e) => match (
            e.downcast_ref::<Forbidden>(),
            e.downcast_ref::<crate::runs::Refused>(),
        ) {
            (Some(Forbidden(m)), _) => {
                eprintln!("runs import refused for {}: {m}", caller.0.user());
                json_reply(StatusCode::FORBIDDEN, json!({"error": m}))
            }
            (_, Some(r)) => json_reply(StatusCode::BAD_REQUEST, json!({"error": r.to_string()})),
            _ => {
                eprintln!("runs import failed: {e:#}");
                crate::report::failure("runs import", &e);
                json_reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "runs import failed"}),
                )
            }
        },
    }
}

/// `POST /runs {import: "<label>", runs: [...], acl?: [...]}`: graded runs imported as the org's, under the import
/// source the label names ([`crate::runs::import`]). Only an admin of the scope's org signed in as themselves (as
/// `/admin` takes them; never through a key), the operator, or the one caller of a server that identifies no one,
/// may: a member records their own runs, a service
/// key records none, and a recorder key acting for a member records that member's. Answers every run's id, in
/// order, and how many were new.
async fn import_runs(
    state: &State,
    store: &Store,
    scope: &Scope,
    (who, via, superuser, acting): (&Principal, &SignIn, bool, bool),
    args: &Value,
) -> Result<Value> {
    if acting {
        return Err(Forbidden(
            "an import is the org's, sent by one of its admins: a key acting for a member records that member's runs \
             only"
                .into(),
        )
        .into());
    }
    let dir = crate::people::directory::Directory::load(store).await?;
    let admin = superuser
        || operator_reads(via)
        || state.fixed()
        || (via.key.is_none()
            && scope
                .org_name()
                .is_some_and(|o| dir.is_admin(who.user(), via, o)));
    if !admin {
        return Err(Forbidden(format!(
            "{} may not import runs into {scope}: an import is the org's, and only its admins (or the operator) \
             send one",
            who.user()
        ))
        .into());
    }
    let label = match &args["import"] {
        Value::String(l) => l.as_str(),
        _ => {
            return Err(crate::runs::Refused(
                "import is the label naming where the runs come from, as a string".into(),
            )
            .into());
        }
    };
    let runs = batch_of(&args["runs"], "runs")?;
    let acl = import_acl(state, &dir, scope, who, &args["acl"])?;
    let done = crate::runs::import(store, scope, who.user(), label, &acl, runs).await?;
    let source = crate::runs::import_source(label)?;
    eprintln!(
        "runs: {} imported {} new of {} runs as {source} into {scope}, readable by {}",
        who.user(),
        done.recorded,
        done.ids.len(),
        acl.join(", ")
    );
    Ok(json!({"run_ids": done.ids, "recorded": done.recorded,
              "already": runs.len() - done.recorded, "import": source}))
}

/// Who reads an import's traces in `scope` ([`import_runs`]): the `acl` it names, each a person of the scope's org
/// (and team), `user:<id>`, or the whole of it, `group:<org>.all`, never `*`; else the org's admins who read the
/// scope, each by their own entry, as the directory has them now (an admin made later reads them as they read
/// every person's runs, through `conversation`). On a server that identifies no one, its one caller's groups, as
/// its own runs are kept, or those of them the `acl` names.
fn import_acl(
    state: &State,
    dir: &crate::people::directory::Directory,
    scope: &Scope,
    who: &Principal,
    named: &Value,
) -> Result<Vec<String>> {
    let bad = |m: String| -> anyhow::Error { crate::runs::Refused(m).into() };
    let named: Option<Vec<String>> = match named {
        Value::Null => None,
        Value::Array(a) if !a.is_empty() => Some(
            a.iter()
                .map(|e| e.as_str().map(|e| e.trim().to_string()))
                .collect::<Option<_>>()
                .ok_or_else(|| bad("acl entries are strings".into()))?,
        ),
        _ => return Err(bad("acl is a list of at least one entry".into())),
    };
    if state.fixed() {
        let own: Vec<String> = who.groups().iter().map(|g| format!("group:{g}")).collect();
        if own.is_empty() {
            return Err(bad(format!(
                "{} can't be named in an ACL, so the imported traces couldn't be kept to it",
                who.user()
            )));
        }
        return match named {
            None => Ok(own),
            Some(n) => match n.iter().find(|e| !own.contains(e)) {
                Some(e) => Err(bad(format!(
                    "acl names who reads the imported traces among this server's caller's groups ({}), not {e}",
                    own.join(", ")
                ))),
                None => Ok(n),
            },
        };
    }
    let Some(org) = scope.org_name() else {
        return Err(bad(format!(
            "{scope} is no org's: runs are imported into an org or a team"
        )));
    };
    let team = match scope {
        Scope::Team(id) => id.split_once('/').map(|(_, t)| t),
        _ => None,
    };
    let readers = |u: &str| dir.holds_member(u, org, team);
    match named {
        Some(n) => {
            let all = format!("group:{}", auth::acl::org_wide(org));
            for e in &n {
                let ok = *e == all
                    || e.strip_prefix("user:")
                        .is_some_and(|u| auth::is_user_id(u) && readers(u));
                if !ok {
                    return Err(bad(format!(
                        "acl names who reads the imported traces within {scope}: a member, user:<id>, or the whole \
                         org, {all}; not {e}"
                    )));
                }
            }
            Ok(n)
        }
        None => {
            let admins: Vec<String> = dir
                .orgs
                .get(org)
                .map(|o| {
                    o.members
                        .iter()
                        .filter(|(u, r)| **r == crate::people::directory::Role::Admin && readers(u))
                        .map(|(u, _)| format!("user:{u}"))
                        .collect()
                })
                .unwrap_or_default();
            if admins.is_empty() {
                return Err(bad(format!(
                    "{scope} has no admin of {org} to keep the imported traces to: name who reads them (acl)"
                )));
            }
            Ok(admins)
        }
    }
}

/// A batch's items: a list of 1 to [`crate::runs::MAX_BATCH`].
fn batch_of<'a>(v: &'a Value, what: &str) -> Result<&'a [Value]> {
    match v.as_array() {
        Some(a) if !a.is_empty() && a.len() <= crate::runs::MAX_BATCH => Ok(a),
        _ => Err(crate::runs::Refused(format!(
            "{what} is a list of 1 to {} items; send more in several requests",
            crate::runs::MAX_BATCH
        ))
        .into()),
    }
}

fn runs_error(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<crate::runs::Refused>() {
        Some(r) => ToolError(r.to_string()).into(),
        None => e,
    }
}

/// `record_run` and `reward_run`, offered where the memory is written.
fn runs_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "record_run",
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
            "description": "Call it once, at the end of a task, to record the run: the task; a condensed trace, \
                each step what you did, the tool calls you made and the key result; the outcome; and the advice \
                key get_advice named. Also the fact ids you used, if any (only facts you read here). The trace is \
                kept for you alone, and once its outcome is scored it teaches get_advice. Answers with the run_id.",
            "inputSchema": {"type": "object", "properties": {
                "task": {"type": "string", "description": "The task, as you were given it"},
                "trace": {"type": "string", "description": "Each step, condensed: what you did, the tool calls and the key result"},
                "outcome": {"type": "string", "description": "How it ended: the answer or result"},
                "advice": {"type": "string", "description": "The situation key get_advice named (its reply starts with `Situation: <key>`)"},
                "used": {"type": "array", "items": {"type": "string"}, "description": "Fact ids the run relied on"},
            }, "required": ["task", "trace"]},
        }),
        json!({
            "name": "reward_run",
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
            "description": "Once a run's outcome is known, score it from -1 (it went wrong) to 1 (it worked), with a \
                short reason. Only for runs you recorded.",
            "inputSchema": {"type": "object", "properties": {
                "run_id": {"type": "string"},
                "reward": {"type": "number", "minimum": -1, "maximum": 1},
                "reason": {"type": "string"},
            }, "required": ["run_id", "reward"]},
        }),
    ]
}

/// The `feedback_memory` tool, offered where the memory is written.
fn feedback_tool() -> Value {
    json!({
        "name": "feedback_memory",
        "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
        "description": "Say whether a fact, or a skill you loaded or advice handed you (its `Skill:` line), helped: \
            positive, or negative / \
            very_negative when it was wrong, stale or misled you, with a short reason. One vote per person per fact \
            or skill (a later one replaces yours). Search shows each fact's tally, never who gave it; the reasons go \
            to the memory's owners, and a skill's to the review that proposes its next revision.",
        "inputSchema": {"type": "object", "properties": {
            "fact_id": {"type": "string", "description": "The fact's id, or skill:<name> for a skill"},
            "signal": {"type": "string", "enum": ["positive", "negative", "very_negative"]},
            "reason": {"type": "string", "description": "Why, in a sentence"},
        }, "required": ["fact_id", "signal"]},
    })
}

/// The `log_answer` tool, offered where the memory is written.
fn log_answer_tool() -> Value {
    json!({
        "name": "log_answer",
        "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
        "description": "After answering from this memory, record the question and the fact ids the final answer \
            cited (only facts you read here), and optionally the answer and a rating. This is \
            how the memory learns which questions it serves. Answers with the answer_id; to rate it later, call \
            again with answer_id and rating.",
        "inputSchema": {"type": "object", "properties": {
            "question": {"type": "string"},
            "cited": {"type": "array", "items": {"type": "string"}, "description": "Fact ids the answer cited"},
            "answer": {"type": "string"},
            "rating": {"type": "string", "enum": ["helpful", "not_helpful"]},
            "answer_id": {"type": "string", "description": "Rate an answer you logged before"},
        }},
    })
}

/// `get_episode` with a document key: its version as of `as_of` (a date is the end of that day), or
/// the keys under it when it ends in "/"; a key with no version visible then reads as a fact's subject or id
/// ([`episode_page::of_facts`]), else names its neighbours.
async fn document_text(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    key: &str,
    args: &Value,
) -> Result<String> {
    // Documents are the caller's own scope's; a fact's subject or id is looked for in every scope read.
    let session: &Session = reads;
    use crate::query::schema::{day_micros, parse_day, parse_instant};
    let at = match args["as_of"].as_str().map(str::trim) {
        None => None,
        Some(t) => Some(
            if chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d").is_ok() {
                parse_day(t).map(|d| day_micros(d + chrono::Days::new(1)) - 1)
            } else {
                parse_instant(t)
            }
            .map_err(|_| ToolError(format!("as_of {t:?} is not a date or time")))?,
        ),
    };
    if key.ends_with('/') {
        let keys = session.documents(who, key, at);
        return Ok(if keys.is_empty() {
            format!("no documents under {key}")
        } else {
            keys.join("\n")
        });
    }
    if let Some((id, t, body)) = session.document(store, who, key, at).await? {
        let day = chrono::DateTime::from_timestamp_micros(t)
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_default();
        // A part of a session's transcript (up to megabytes) is read as its episode is: a page of turns at a time.
        if key.starts_with(crate::transcripts::PREFIX) {
            let part = episode_page::page(session, store, args, &id, &body).await?;
            return Ok(format!("{key} (version of {day}, episode {id})\n\n{part}"));
        }
        return Ok(format!(
            "{key} (version of {day})\n\n{}",
            String::from_utf8_lossy(&body)
        ));
    }
    if let Some(text) = episode_page::of_facts(reads, store, who, args, key).await? {
        return Ok(text);
    }
    let dir = key.rsplit_once('/').map_or("", |(d, _)| d);
    let near = session.documents(
        who,
        &format!("{dir}{}", if dir.is_empty() { "" } else { "/" }),
        at,
    );
    Ok(format!(
        "no document {key}{}",
        if near.is_empty() {
            String::new()
        } else {
            format!(
                "; documents nearby:\n{}",
                near.into_iter().take(40).collect::<Vec<_>>().join("\n")
            )
        }
    ))
}

/// The `remember_memory` tool, as offered where it writes.
fn remember_tool(writes: Writes, scope: &Scope, shared_at: usize) -> Value {
    let description = match writes {
        Writes::Scope => format!(
            "Add text to this memory ({scope}) as a source episode: get_episode reads it, and start_session \
             hands the user's own back in later conversations. Call it without being asked when the user states \
             a preference, corrects you, or settles a decision or procedure, in that turn, and when they ask you \
             to remember something. It is theirs alone (`for` \"me\", the default): AmpUp Memory shares it with \
             everyone in {scope} once at least {shared_at} people have said the same. `for` \"team\" is for a \
             document or note that isn't anyone's feedback. Never small talk, secrets or raw tool output.",
        ),
        _ => "Queue text (a decision, a meeting note, a thread) for the team memory; facts are \
              extracted from it at the next scheduled ingest (about 15 minutes). By default it's visible to \
              the whole team; `acl` narrows it to entries you hold: \"user:<your email>\" or \
              \"group:<a group you're in>\"."
            .to_string(),
    };
    // Who reads it, where it is written now: whose it is (`for`), named by the server from who signed in, not an
    // ACL the agent spells out (`acl` still works by name). A queued write keeps its ACL.
    let whose = match writes {
        Writes::Scope => json!({"type": "string", "enum": ["me", "team"],
            "description": "Whose it is: \"me\" (default), the user alone; \"team\", everyone who reads this memory"}),
        _ => json!({"type": "array", "items": {"type": "string"}, "description": "Who may see it"}),
    };
    let key = if writes == Writes::Scope {
        "for"
    } else {
        "acl"
    };
    json!({
        "name": "remember_memory",
        "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false},
        "description": description,
        "inputSchema": {"type": "object", "properties": {
            "source": {"type": "string", "description": "Where it came from, e.g. slack:#eng or call:2026-10-11"},
            "body": {"type": "string", "description": "The text to remember"},
            key: whose,
        }, "required": ["source", "body"]},
    })
}

/// `remember_memory`'s arguments with `for` turned into who reads it: "me" the caller alone (`mine`, which the
/// server names), "team" everyone who reads the scope. An `acl` given is kept as it is. With neither, the caller's
/// alone where they have an entry of their own (or a server with one caller); else (a service key) everyone's,
/// since no one person's it can be.
fn remember_for(state: &State, who: &Principal, args: &Value) -> Result<Value> {
    let mut args = args.clone();
    if args["acl"].as_array().is_some_and(|a| !a.is_empty()) {
        return Ok(args);
    }
    match args["for"].as_str() {
        Some("team") => {}
        Some("me") => args["mine"] = json!(true),
        None if !own_entry(who).contains('<') || state.fixed() => args["mine"] = json!(true),
        None => {}
        Some(other) => {
            return Err(ToolError(format!("for is \"me\" or \"team\", not {other:?}")).into());
        }
    }
    Ok(args)
}

/// The source an agent's write is recorded under: the tool, its author (an email, or `key:<org>/<name>`
/// for a service key), then the source the caller named. Who wrote it is part of the source, so nobody
/// can file a memory as `slack:#exec`, and every reader of the episode sees who wrote it.
fn provenance(who: &Principal, source: &str) -> String {
    format!("{REMEMBER_SOURCE}:{}:{source}", who.user())
}

/// `close_memory` and `/close`: end a fact the caller can see, with their reason as the closure's evidence,
/// remembered as their own episode (signed like `remember_memory`, and readable by `acl`, default everyone
/// who reads the scope). The fact ends for those who may read the reason. Answers (fact id, episode id).
async fn close(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    args: &Value,
) -> Result<(String, String)> {
    let fact_id = args["fact_id"].as_str().unwrap_or_default().trim();
    let reason = args["reason"].as_str().unwrap_or_default();
    if fact_id.is_empty() || reason.trim().is_empty() {
        return Err(ToolError("fact_id and reason are required".into()).into());
    }
    let end = match args["when"].as_str() {
        Some(w) => query::schema::parse_instant(w).map_err(|e| ToolError(format!("when: {e}")))?,
        None => crate::now_micros(),
    };
    if end > crate::now_micros() + SKEW {
        return Err(ToolError("when: a fact can't be ended in the future".into()).into());
    }
    let Some(fact) = store.fact_seen(scope, who, fact_id).await? else {
        return Err(ToolError(format!("no fact {fact_id} you can read in {scope}")).into());
    };
    // One end per fact as the caller sees it: a later closure would otherwise replace an earlier one (the
    // newest a reader can see wins), re-opening a fact someone else ended.
    if fact.valid_to.is_some() {
        return Err(ToolError(format!("{fact_id} has already ended")).into());
    }
    if end <= fact.valid_from {
        return Err(ToolError(format!(
            "a fact ends after it began: {fact_id} holds from {}",
            fact.valid_from
        ))
        .into());
    }
    let acl = match args["acl"].as_array().filter(|a| !a.is_empty()) {
        Some(a) => remember_acl(&state.groups, who, Some(a))?,
        None => vec!["*".to_string()],
    };
    let entries: Vec<&str> = acl.iter().map(String::as_str).collect();
    let (reason, _) = redacted_for(store, scope, reason).await?;
    let ep = crate::Episode::sourced(
        &provenance(who, &format!("close:{fact_id}")),
        reason.as_bytes(),
        &entries,
    );
    crate::episode_types::check(&ep).map_err(|e| ToolError(format!("{e:#}")))?;
    store
        .close_facts(scope, MAIN, who.user(), &[(fact_id, end, &ep)])
        .await?;
    Ok((fact_id.to_string(), ep.episode_id))
}

/// Most facts one `/facts` request may carry.
const MAX_FACTS: usize = 500;

/// How far ahead of this server's clock a caller-given time may be (clock skew), in microseconds.
const SKEW: i64 = 5 * 60 * 1_000_000;

/// Words that ground nothing: a fact's entity and value must each match a cited text in their other words.
const STOPWORDS: [&str; 24] = [
    "the", "and", "for", "with", "from", "that", "this", "are", "was", "were", "has", "have",
    "not", "but", "its", "our", "your", "their", "into", "onto", "over", "under", "per", "via",
];

/// `/facts`: facts extracted outside the engine, about episodes the scope already has.
/// - Each cites only episodes the caller may read; any other answers as missing, so nothing is learned of it.
/// - Each carries a quote of at least 12 characters that a cited episode contains, and every content word
///   of its entity and value occurs in the cited text: a caller can't pin a claim on text that doesn't make it.
/// - Its `valid_from` lies between the oldest cited episode and now (default now): no fact dated into the
///   future can outrank every real value, and none can be planted in history before its source.
///
/// Readers see a fact only if they may read every episode it cites. Committed together; answers the new ids.
async fn post_facts(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    args: &Value,
) -> Result<Vec<String>> {
    let rows = args["facts"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| {
            ToolError(
            "body is {facts: [{entity, predicate, value, quote, source_episodes, valid_from?}]}"
                .into(),
        )
        })?;
    if rows.len() > MAX_FACTS {
        return Err(ToolError(format!("at most {MAX_FACTS} facts a request")).into());
    }
    let session = store.pin(scope, MAIN).await?;
    let schema = store.schema(scope, MAIN).await?;
    // Each cited episode's text, squashed, and its words: read once a request.
    let mut texts: HashMap<String, (String, std::collections::HashSet<String>)> = HashMap::new();
    let mut facts = Vec::with_capacity(rows.len());
    let now = crate::now_micros();
    for (i, r) in rows.iter().enumerate() {
        let field = |k: &str| r[k].as_str().unwrap_or_default().trim().to_string();
        let (entity, predicate, value, quote) = (
            field("entity"),
            field("predicate"),
            field("value"),
            field("quote"),
        );
        if entity.is_empty() || predicate.is_empty() || value.is_empty() {
            return Err(ToolError(format!(
                "fact {i}: entity, predicate and value are required"
            ))
            .into());
        }
        // A note's own fact is written with the note (`crate::note_facts`), never posted: none passes as one.
        if predicate == crate::NOTE && entity.starts_with("note:") {
            return Err(ToolError(format!(
                "fact {i}: note:<id> note is a note's own fact, written with the note; remember_memory writes one"
            ))
            .into());
        }
        let cited: Vec<String> = r["source_episodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e.as_str().map(String::from))
            .collect();
        if cited.is_empty() {
            return Err(ToolError(format!(
                "fact {i}: source_episodes names the episodes it comes from"
            ))
            .into());
        }
        for id in &cited {
            if !texts.contains_key(id) {
                let Some(b) = session.episode_body(store, who, id).await? else {
                    return Err(
                        ToolError(format!("no episode {id} you can read in {scope}")).into(),
                    );
                };
                let text = crate::extract::squash(&String::from_utf8_lossy(&b));
                let words = text.split(' ').map(String::from).collect();
                texts.insert(id.clone(), (text, words));
            }
        }
        let needle = crate::extract::squash(&quote);
        if needle.len() < 12 || !cited.iter().any(|id| texts[id].0.contains(&needle)) {
            return Err(ToolError(format!(
                "fact {i}: quote must be at least 12 characters of a cited episode's text"
            ))
            .into());
        }
        let grounded = |s: &str| {
            let content: Vec<String> = crate::extract::squash(s)
                .split(' ')
                .filter(|w| !w.is_empty() && !STOPWORDS.contains(w))
                .map(String::from)
                .collect();
            !content.is_empty()
                && content
                    .iter()
                    .all(|w| cited.iter().any(|id| texts[id].1.contains(w)))
        };
        if !grounded(&entity) || !grounded(&value) {
            return Err(ToolError(format!(
                "fact {i}: every word of the entity and the value must occur in a cited episode's text"
            ))
            .into());
        }
        let valid_from = match &r["valid_from"] {
            Value::Null => now,
            Value::Number(n) => n
                .as_i64()
                .ok_or_else(|| ToolError(format!("fact {i}: valid_from")))?,
            Value::String(t) => query::schema::parse_instant(t)
                .map_err(|e| ToolError(format!("fact {i}: valid_from: {e}")))?,
            _ => return Err(ToolError(format!("fact {i}: valid_from is µs or a date")).into()),
        };
        let times = store.episode_times(scope, &cited).await?;
        let oldest = times.values().copied().min().unwrap_or(now);
        if valid_from > now + SKEW || valid_from < oldest {
            return Err(ToolError(format!(
                "fact {i}: valid_from must lie between its oldest cited episode and now"
            ))
            .into());
        }
        let tags: Vec<String> = match &r["tags"] {
            Value::Null => vec![],
            Value::Array(a) => a
                .iter()
                .map(|t| t.as_str().map(|t| t.trim().to_lowercase()))
                .collect::<Option<Vec<_>>>()
                .filter(|ts| ts.len() <= crate::MAX_TAGS && ts.iter().all(|t| crate::valid_tag(t)))
                .ok_or_else(|| {
                    ToolError(format!(
                        "fact {i}: tags is a list of at most {} tags, each lower-case letters, digits, _ and -",
                        crate::MAX_TAGS
                    ))
                })?,
            _ => return Err(ToolError(format!("fact {i}: tags is a list")).into()),
        };
        let mut f = crate::Fact::new(&entity, &predicate, &value);
        f.tags = tags.into_iter().map(crate::SharedStr::from).collect();
        f.source_episodes = cited.into_iter().map(crate::SharedStr::from).collect();
        f.quote = Some(quote.chars().take(300).collect::<String>().into());
        f.valid_from = valid_from;
        if let Some(s) = &schema {
            s.normalize(&mut f.clone())
                .map_err(|e| ToolError(format!("fact {i}: {e:#}")))?;
        }
        facts.push(f);
    }
    store.commit(scope, who.user(), &[], &facts).await?;
    Ok(facts.into_iter().map(|f| f.fact_id).collect())
}

/// `forget_memory` given words rather than an id: the caller's own notes that hold them and, where a note says more than
/// the part someone wants gone, the facts drawn from them that hold the words, each one to end with close_memory.
/// Forgets nothing.
async fn forget_matching(
    session: &crate::Session,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    m: &str,
) -> Result<String> {
    let found = crate::keep::own_matching(session, store, who, m).await?;
    // Its informative words: "who is on call for ledgerline" asks about "call" and "ledgerline", which a fact
    // names, not "who" or "is".
    const ASKING: [&str; 12] = [
        "who", "what", "when", "where", "which", "how", "about", "told", "said", "that", "this",
        "the",
    ];
    let words: Vec<String> = crate::search::terms(m)
        .into_iter()
        .filter(|w| {
            w.chars().count() >= 3
                && !ASKING.contains(&w.as_str())
                && !STOPWORDS.contains(&w.as_str())
        })
        .collect();
    // A note often says more than the part someone wants gone ("forget who's on call" from a note that also says
    // where the service runs): the open facts drawn from what they wrote (notes, their sessions' records) that hold
    // the words, each one to end on its own.
    let facts = match words.is_empty() {
        true => vec![],
        false => {
            store
                .facts_from(scope, who, who.user(), &HashSet::new(), 2_000)
                .await?
                .0
        }
    };
    let parts: Vec<String> = facts
        .iter()
        .filter(|f| f.valid_to.is_none())
        .filter(|f| {
            let held = crate::search::terms(&format!("{} {} {}", f.entity, f.predicate, f.value));
            words.iter().all(|w| held.contains(w))
        })
        .take(10)
        .map(|f| {
            format!(
                "- {}: {} · {}: {}",
                f.fact_id, f.entity, f.predicate, f.value
            )
        })
        .collect();
    if found.is_empty() && parts.is_empty() {
        return Ok(format!("none of your notes holds every word of {m:?}"));
    }
    let mut out = String::new();
    if !found.is_empty() {
        out.push_str(&format!(
            "your notes holding {m:?}, newest first (nothing forgotten yet):\n{}\n",
            found
                .iter()
                .map(|(id, t)| format!("- {id}: {t}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
        // Each note's sentences that hold one of the words: one of them can go on its own, before any fact is
        // drawn from it.
        let bodies = store
            .episode_bodies(scope, found.iter().map(|(id, _)| id.clone()).collect())
            .await?;
        let mut lines = vec![];
        for (id, _) in &found {
            let Some(text) = bodies
                .get(id)
                .map(|b| String::from_utf8_lossy(b).to_string())
            else {
                continue;
            };
            for s in sentences(&text) {
                let held = crate::search::terms(s);
                if words.iter().any(|w| held.contains(w)) && crate::holds_sentence(&text, s) {
                    lines.push(format!("- episode_id {id}, sentence {s:?}"));
                }
            }
        }
        if !lines.is_empty() {
            out.push_str(&format!(
                "Their sentences holding those words:\n{}\nWhen only that sentence should go, forget it with \
                 forget_memory, its episode_id and the sentence as listed: no one reads it any more, nor a fact \
                 drawn from it, and the rest of the note stays. ",
                lines.into_iter().take(20).collect::<Vec<_>>().join("\n")
            ));
        }
    }
    if !parts.is_empty() {
        out.push_str(&format!(
            "What was drawn from what you remembered that holds those words:\n{}\nWhen only that part stopped \
             being true or should no longer be used, forget each with forget_memory by its fact_id: no one reads \
             it or the sentence it came from any more, and the rest of each note stays. ",
            parts.join("\n")
        ));
    }
    out.push_str(
        "Forget a whole note by its episode_id only when the user wants all of it gone; confirm with them first.",
    );
    Ok(out)
}

/// `text`'s sentences, as a note is written: split after `.`, `!` or `?` followed by a space, and at line breaks.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = vec![];
    for line in text.lines() {
        let mut start = 0;
        let b = line.as_bytes();
        for i in 0..b.len() {
            if matches!(b[i], b'.' | b'!' | b'?') && b.get(i + 1).is_none_or(|c| *c == b' ') {
                out.push(line[start..=i].trim());
                start = i + 1;
            }
        }
        out.push(line[start..].trim());
    }
    out.retain(|s| !s.is_empty());
    out
}

/// `forget_memory` with an `episode_id` and a `sentence`: forget one sentence of what the caller wrote (a note, a
/// session's record), before or after facts are drawn from it. Search serves no passage holding it in what they
/// wrote, and no fact quoting it or stating it drawn only from their words, now or extracted later
/// ([`Store::forget_fact`], under [`crate::sentence_key`]); the rest of the note stays. The same answer for an
/// episode that isn't theirs as for one that doesn't exist.
async fn forget_sentence(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    episode_id: &str,
    sentence: &str,
) -> Result<String> {
    let missing = || {
        ToolError(format!(
            "no episode {episode_id} of what you wrote in {scope}"
        ))
    };
    let vis = store.visibility(scope, MAIN).await?;
    let me = crate::origin::sayer_id(&format!("{REMEMBER_SOURCE}:{}", who.user()));
    if vis.episode_sayer(episode_id) != Some(me) || !vis.can_see_episode(episode_id, who) {
        return Err(missing().into());
    }
    let bodies = store
        .episode_bodies(scope, vec![episode_id.to_string()])
        .await?;
    let Some(text) = bodies
        .get(episode_id)
        .map(|b| String::from_utf8_lossy(b).to_string())
    else {
        return Err(missing().into());
    };
    let sentence = sentence.trim();
    if !crate::holds_sentence(&text, sentence) {
        return Err(ToolError(format!(
            "episode {episode_id} doesn't hold {sentence:?} as written (a sentence of at least a few words, \
             copied from it): forget_memory with `matching` lists its sentences"
        ))
        .into());
    }
    let key = crate::sentence_key(who.user(), sentence);
    store
        .forget_fact(scope, who.user(), &key, Some(sentence))
        .await?;
    Ok(format!(
        "forgot {sentence:?} from episode {episode_id}: search serves no one it, or a fact stating it drawn from \
         what you wrote, any more; the rest of the note stays"
    ))
}

/// `forget_memory` with a `fact_id`: forget one fact drawn only from the caller's own words (a note, a session's
/// record), and the sentence it quotes wherever they wrote it ([`Store::forget_fact`]): what is left of the note
/// stays. The same answer for a fact that isn't theirs as for one that doesn't exist.
async fn forget_fact(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    fact_id: &str,
) -> Result<String> {
    let missing = || {
        ToolError(format!(
            "no fact {fact_id} drawn from what you remembered in {scope}"
        ))
    };
    let Some(fact) = store.fact_seen(scope, who, fact_id).await? else {
        return Err(missing().into());
    };
    let vis = store.visibility(scope, MAIN).await?;
    let me = crate::origin::sayer_id(&format!("{REMEMBER_SOURCE}:{}", who.user()));
    // Every word it cites is theirs: a fact someone else's words also support isn't one person's to take away.
    if fact.source_episodes.is_empty()
        || !fact
            .source_episodes
            .iter()
            .all(|e| vis.episode_sayer(e) == Some(me))
    {
        return Err(missing().into());
    }
    store
        .forget_fact(scope, who.user(), fact_id, fact.quote.as_deref())
        .await?;
    Ok(match fact.quote {
        Some(q) => format!(
            "forgot fact {fact_id}: search serves no one it, or {q:?} from what you wrote, any more"
        ),
        None => format!(
            "forgot fact {fact_id}: search serves no one it any more (it quotes no sentence, so other facts drawn from the \
             same words stay)"
        ),
    })
}

/// `forget_memory` and `/forget`: forget an episode the caller remembered. The same answer for an episode
/// that isn't theirs as for one that doesn't exist, so it says nothing of others' memories.
async fn forget(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    episode_id: &str,
) -> Result<String> {
    if episode_id.trim().is_empty() {
        return Err(ToolError("episode_id is required".into()).into());
    }
    let me = who.user();
    // A part of a session's transcript goes in every version, so no earlier send of it is read again; and the record
    // of what they were served just before writing a note (`crate::echo`) goes with the note. All in the note's own
    // commit: each forget is an owner check and a ledger append, and a state of the scope built again before the next.
    let (parts, records) = {
        store.invalidate(crate::SYSTEM_NS, crate::LEDGER);
        store.invalidate(&scope.namespace(), crate::EPISODES);
        let session = store.pin(scope, MAIN).await?;
        (
            crate::transcripts::other_versions(session.vis(), episode_id),
            crate::echo::versions(session.vis(), episode_id),
        )
    };
    crate::phases::mark("forget: versions");
    let (part, record) = (
        |s: &str| crate::transcripts::is_theirs(s, me),
        |s: &str| crate::echo::is_theirs(s, me),
    );
    let also: Vec<(String, &crate::IsAuthor<'_>)> = parts
        .iter()
        .map(|v| (v.clone(), &part as &crate::IsAuthor<'_>))
        .chain(
            records
                .iter()
                .map(|v| (v.clone(), &record as &crate::IsAuthor<'_>)),
        )
        .collect();
    let mine = |source: &str| remembered_by(source) == Some(me);
    if let Some(forgot) = store
        .forget_with(scope, me, episode_id, &mine, &also)
        .await?
    {
        crate::phases::mark("forget: committed");
        let more = forgot[..parts.len()].iter().filter(|f| **f).count();
        // The calls the training log kept that read it go with it, not at the next sweep.
        if let Err(e) = crate::extract::train_log::purge_ref(scope, "episode", episode_id).await {
            eprintln!("training log: not purged of episode {episode_id}: {e:#}");
        }
        crate::phases::mark("forget: training log");
        // And what it gave their profile: no version of it keeps what the note said.
        crate::profile::forgotten(store, scope, me, state.fixed(), episode_id).await?;
        crate::phases::mark("forget: profile");
        if more > 0 {
            return Ok(format!(
                "forgot episode {episode_id}, and {more} other version{} of the same transcript part",
                if more == 1 { "" } else { "s" }
            ));
        }
        Ok(format!("forgot episode {episode_id}"))
    } else {
        Err(ToolError(format!(
            "no episode {episode_id} remembered by {} in {scope}",
            who.user()
        ))
        .into())
    }
}

/// Who remembered an episode, from its source (see [`provenance`]): a service key's `key:<org>/<name>`, else
/// everything up to the next `:` (an email or a user id). Parsed, not prefix-matched: a user named `key` must
/// not pass for the author of `key:globex/ci`'s notes. None for an episode no agent remembered.
fn remembered_by(source: &str) -> Option<&str> {
    let rest = source.strip_prefix(REMEMBER_SOURCE)?.strip_prefix(':')?;
    let skip = if rest.starts_with("key:") { 4 } else { 0 };
    let end = skip + rest[skip..].find(':')?;
    Some(&rest[..end])
}

/// `remember_memory`'s source and body, checked.
fn remember_args(args: &Value) -> Result<(&str, &str)> {
    remember_args_as(args, false)
}

/// [`remember_args`], where `learned` (what a person added in Studio, which `/learn` files) lets the source be one the
/// server files that under ([`crate::origin::LEARNED`], [`crate::origin::RECORDED`]): no caller's note may take it.
fn remember_args_as(args: &Value, learned: bool) -> Result<(&str, &str)> {
    let source = args["source"].as_str().unwrap_or_default().trim();
    let body = args["body"].as_str().unwrap_or_default();
    if source.is_empty() || body.trim().is_empty() {
        return Err(ToolError("source and body are required".into()).into());
    }
    // What the server files under a person's own name (their profile, `crate::profile::SOURCE_TAIL`) is never a
    // note: no note takes its source.
    if source
        .get(..9)
        .is_some_and(|s| s.eq_ignore_ascii_case("memstore:"))
        && !(learned && (crate::origin::learned(source) || crate::origin::recorded(source)))
    {
        return Err(ToolError(format!(
            "source {source:?}: sources under memstore: are AmpUp Memory's own"
        ))
        .into());
    }
    // What the server keeps from what a person typed (`crate::keep`) is filed under `keep`: no caller writes as it,
    // so what the share counts as people having said is only what the server kept.
    if crate::keep::is_kept(&source.to_ascii_lowercase()) {
        return Err(ToolError(format!(
            "source {source:?}: {} is where AmpUp Memory files what it keeps",
            crate::keep::SOURCE
        ))
        .into());
    }
    // A hook's whole session (up to 1,500,000 characters) fits, with room for its request around it.
    if body.len() > MAX_INGEST_BODY * 7 / 8 {
        return Err(ToolError("body is too long".into()).into());
    }
    Ok((source, body))
}

/// `remember_memory` with no inbox: one episode into the selected org's or team's memory. The directory
/// decides who reads that memory, so by default everyone who does sees it; `acl` narrows it to entries
/// the caller holds.
async fn remember_here(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    args: &Value,
) -> Result<String> {
    let (id, readers) = commit_remembered(state, store, scope, who, args).await?;
    Ok(format!(
        "remembered in {scope} as episode {id}, visible to {readers}"
    ))
}

/// What a person typed into an advice or session call (`question`, `context`, `conversation_so_far`, `task`,
/// `transcript`, `outcome`, `reason`, and a tool event's text) with every word that looks like a credential masked
/// ([`crate::hook::redact`]: known key prefixes such as `sk-`, `ghp_` and `AKIA`, JWTs, long random-looking words,
/// and the values of `password=` and the like). Masked as the call arrives, so a key pasted into a prompt reaches
/// none of what reads it: routing and its decisions and embedding calls, the fit and usefulness checks, what is kept
/// of what the user said, the session's row and the training log. Before, only what was stored was masked, and a
/// key pasted as a prompt went to every one of those models and was kept whole in the training log.
fn said_redacted(mut args: Value) -> Value {
    fn mask(v: &mut Value) {
        if let Some(t) = v.as_str() {
            let masked = crate::hook::redact(t);
            if masked != t {
                *v = json!(masked);
            }
        }
    }
    let Some(o) = args.as_object_mut() else {
        return args;
    };
    for k in [
        "question",
        "context",
        "conversation_so_far",
        "task",
        "transcript",
        "outcome",
        "reason",
    ] {
        if let Some(v) = o.get_mut(k) {
            mask(v);
        }
    }
    // A tool event's arguments and result: the hooks mask them before they send them, other callers may not.
    if let Some(event) = o.get_mut("event").and_then(Value::as_object_mut) {
        event.values_mut().for_each(mask);
    }
    args
}

/// `text` as `scope` stores it: with its personal identifiers replaced where the scope's team or org asks
/// ([`crate::directory::Settings::pii`]), and what was replaced. A directory that can't be read refuses the write,
/// since storing the text as it is would be the unsafe answer.
async fn redacted_for(
    store: &Store,
    scope: &Scope,
    text: &str,
) -> Result<(String, crate::pii::Found)> {
    if !store.directory().await?.dir.redacts_pii(scope) {
        return Ok((text.to_string(), Default::default()));
    }
    let (out, found) = crate::pii::redact(text);
    found.count();
    Ok((out, found))
}

/// Commit one remembered text into `scope` as an episode: its id, and who may read it.
async fn commit_remembered(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    args: &Value,
) -> Result<(String, String)> {
    commit_note(state, store, scope, who, args, false, None, vec![]).await
}

/// [`commit_remembered`] of what a person added in Studio (`/learn`), filed under [`crate::origin::LEARNED`] so it
/// reads as their own statement, not an agent's note.
async fn commit_learned(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    args: &Value,
) -> Result<(String, String)> {
    commit_note(state, store, scope, who, args, true, None, vec![]).await
}

/// [`commit_learned`] of a recording a person added in Studio, its transcript filed as a call
/// ([`crate::origin::RECORDED`]), said at `at` (microseconds) when it is known when it was recorded, and about
/// `about` (the meeting it is the record of, so the engine's facts about it are kept).
async fn commit_recorded(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    args: &Value,
    at: Option<i64>,
    about: Vec<String>,
) -> Result<(String, String)> {
    commit_note(state, store, scope, who, args, true, at, about).await
}

#[allow(clippy::too_many_arguments)]
async fn commit_note(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    args: &Value,
    learned: bool,
    at: Option<i64>,
    about: Vec<String>,
) -> Result<(String, String)> {
    let (source, body) = remember_args_as(args, learned)?;
    let (body, _) = redacted_for(store, scope, body).await?;
    let body = body.as_str();
    // What the share pass writes is filed under its own author: no caller writes as it.
    if who.user() == crate::keep::SHARER {
        return Err(ToolError(format!(
            "{} writes only what AmpUp Memory shares",
            crate::keep::SHARER
        ))
        .into());
    }
    let acl = match (scope, args["acl"].as_array().filter(|a| !a.is_empty())) {
        // A person's own memory is theirs alone, whatever was asked. A server that identifies no one has one
        // caller, the only one who reaches this scope.
        (Scope::User(_), _) if crate::auth::is_user_id(who.user()) => {
            vec![format!("user:{}", who.user())]
        }
        (Scope::User(_), _) if state.fixed() => vec!["*".to_string()],
        (Scope::User(_), _) => {
            return Err(ToolError(format!(
                "{} can't be named in an ACL, so it has no own memory here",
                who.user()
            ))
            .into());
        }
        // `mine`: the caller's alone (a coding agent's session note, which holds what they said), named by the
        // server since the hook doesn't know who it signs in as. A server with one caller has no one else.
        _ if args["mine"].as_bool() == Some(true) => match own_entry(who) {
            own if !own.contains('<') => vec![own],
            _ if state.fixed() => vec!["*".to_string()],
            _ => {
                return Err(ToolError(format!(
                    "{} can't be named in an ACL, so nothing can be theirs alone",
                    who.user()
                ))
                .into());
            }
        },
        (_, Some(a)) => remember_acl(&state.groups, who, Some(a))?,
        (_, None) => vec!["*".to_string()],
    };
    let entries: Vec<&str> = acl.iter().map(String::as_str).collect();
    // The id covers the source, and with it the author: the same text from someone else is another
    // episode, so nobody can re-ACL (hide or widen) or take over an episode another author wrote by
    // writing its body again. The newest ACL row of an id wins (`Store::episode_acls`).
    let mut ep = crate::Episode::sourced(&provenance(who, source), body.as_bytes(), &entries);
    if let Some(at) = at {
        ep.occurred_at = at;
    }
    ep.about = about;
    crate::episode_types::check(&ep).map_err(|e| ToolError(format!("{e:#}")))?;
    let readers = match entries.as_slice() {
        ["*"] => format!("everyone who reads {scope}"),
        _ => acl.join(", "),
    };
    // `document`: the text is a new version of that document. The same text as the version the caller
    // sees now is no new version (teammates importing the same CLAUDE.md add it once).
    match &args["document"] {
        Value::Null => {}
        Value::String(d) if !d.trim().is_empty() && d.len() <= 512 => {
            // Only starter memory is kept in versions through a note: any other document (a goal's, advice, a
            // connector's) is written by what owns it.
            if !d.starts_with(crate::extract::STARTER) || reserved_document(d) {
                return Err(ToolError(format!(
                    "document: a note keeps only starter memory in versions, under {}",
                    crate::extract::STARTER
                ))
                .into());
            }
            // Starter memory is extracted where nothing else is: a repo's instructions, not a corpus.
            if body.len() > STARTER_MAX_BYTES {
                return Err(ToolError(format!(
                    "document: starter memory is at most {} KB",
                    STARTER_MAX_BYTES / 1024
                ))
                .into());
            }
            if let Some((id, _, current)) = store.document(scope, who, d, None).await?
                && current == body.as_bytes()
            {
                return Ok((id, readers));
            }
            ep.document = Some(d.clone());
        }
        _ => return Err(ToolError("document is a key of at most 512 bytes".into()).into()),
    }
    let id = ep.episode_id.clone();
    // In a session, on its branch where its org gives each session one (`crate::sessions::branch_of`).
    let branch = match args["session_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sid) => crate::sessions::branch_of(store, scope, who, sid, true).await?,
        None => None,
    };
    // What its writer's reads served them just before, recorded with it so reconcile can tell an echo of it
    // (`crate::echo`).
    let served = crate::echo::before(scope, who.user());
    let mut eps = vec![ep];
    if !served.is_empty() {
        eps.push(crate::echo::record(&eps[0], who.user(), &served));
    }
    // The same note sent again (a hook's write retried after it timed out, an agent remembering the same text twice)
    // is the same episode with a new time: where main holds it already but for that time, it isn't written again,
    // nor its facts or its record. Written, it would change only the time, and the next read would wait for a full
    // build of the scope's state. A time the caller gave is theirs to change, and a session's branch is written.
    // Copies sent at once are checked one after the other, each once the one before is written
    // (`crate::sessions::one_write`), even when the request that wrote it was dropped (`crate::sessions::landed`).
    let mut turn = match branch.is_none() && at.is_none() {
        true => Some(crate::sessions::one_write(scope, &id).await),
        false => None,
    };
    if turn.is_some() {
        let held = store.held_but_time(scope, &eps).await?;
        if held.contains(&id) {
            eprintln!("remember into {scope}: {id} held on main already, not written again");
            return Ok((id, readers));
        }
        eps.retain(|e| !held.contains(&e.episode_id));
    }
    // A note theirs alone: their profile may be due a fold (`crate::profile`).
    let note = eps[0].document.is_none()
        && match entries.as_slice() {
            [one] => *one == format!("user:{}", who.user()) || (state.fixed() && *one == "*"),
            _ => false,
        };
    // A note is a fact too, on each thing it names, citing it alone: read by who reads the note
    // (`crate::note_facts`).
    let facts = crate::note_facts::facts_for(store, scope, &eps[..1]).await;
    let readers = match (&branch, turn.take()) {
        (Some(b), _) => {
            store.commit_on(scope, b, who.user(), &eps, &facts).await?;
            format!(
                "{readers}, on this session's branch {b} (it merges into main once the session ends)"
            )
        }
        (None, Some(turn)) => {
            let (store, scope_of, user) = (store.clone(), scope.clone(), who.user().to_string());
            crate::sessions::landed(scope, turn, async move {
                store.commit(&scope_of, &user, &eps, &facts).await
            })
            .await?;
            readers
        }
        (None, None) => {
            store.commit(scope, who.user(), &eps, &facts).await?;
            readers
        }
    };
    if note {
        crate::profile::noted(
            store.clone(),
            scope.clone(),
            who.user().to_string(),
            state.fixed(),
        );
    }
    Ok((id, readers))
}

/// Why `who` may not write here: a viewer of the org they read ([`SignIn::read_only`]), or a reader key (which a
/// writer or ingest key of `scope` could stand in for).
fn reads_only_why(who: &Principal, via: &SignIn, scope: Option<&Scope>) -> String {
    match (via.read_only, scope) {
        (true, _) => format!(
            "{} only reads: they are a viewer of this org, or came with a reader key",
            who.user()
        ),
        (false, Some(s)) => format!(
            "{} only reads: it is a reader key (a writer or ingest key may write to {s})",
            who.user()
        ),
        (false, None) => format!("{} only reads: it is a reader key", who.user()),
    }
}

/// Where `remember_memory` and `/remember` write for this caller. An org's or team's memory the directory gave
/// the caller takes their writes, inbox or not: the inbox is one per deployment, drained into the default org's
/// memory (`deploy/gcp/ingest.sh`), so an org's writes never go there. Else the inbox where there is one; else the
/// served scope on a single person's store ([`Options::writes_here`]). The default org is the catalog's existing
/// memory, whose episodes carry their sources' ACLs: it is written through ingest (or the inbox) only.
fn writes_for(
    state: &State,
    via: &SignIn,
    scope: &Scope,
    sel_org: Option<&str>,
    sel_team: Option<&str>,
) -> Writes {
    // A person's own scope (`?scope=mine`, the only way a person reaches a user scope but on the dev
    // loop's server) takes their writes directly, whatever else this server writes to; so does an org's or
    // team's memory the directory routed the caller to.
    if (matches!(scope, Scope::User(_)) && (via.person || state.fixed()))
        || (through_directory(state, via, sel_org, sel_team)
            && scope.org_name().is_some_and(|o| o != crate::DEFAULT_ORG))
    {
        Writes::Scope
    } else if inbox_table().is_some() {
        Writes::Inbox
    } else if state.writes_here {
        Writes::Scope
    } else {
        Writes::No
    }
}

/// `remember_memory`: one row into the BigQuery inbox, readable by `acl` (default: the deployment's audience).
/// A caller may only name entries they hold, so nobody can plant memories in someone else's view.
async fn remember(state: &State, who: &Principal, args: &Value) -> Result<String> {
    let (source, body) = remember_args(args)?;
    let acl = remember_acl(&state.groups, who, args["acl"].as_array())?;
    // Queued only if the load would take it: of an episode type, its body read as that type.
    crate::episode_types::check(&crate::Episode::sourced(
        &provenance(who, source),
        body.as_bytes(),
        &[],
    ))
    .map_err(|e| ToolError(format!("{e:#}")))?;
    let table = inbox_table().ok_or_else(|| anyhow::anyhow!("no inbox"))?;
    platform::bigquery_dml(
        &format!("INSERT `{table}` (source, body, occurred_at, acl) VALUES (@source, @body, CURRENT_TIMESTAMP(), @acl)"),
        &[
            // Who wrote it is part of the source, so nobody can file a memory as `slack:#exec`.
            ("source", "STRING", json!(provenance(who, source))),
            ("body", "STRING", json!(body)),
            ("acl", "ARRAY<STRING>", json!(acl)),
        ],
    )
    .await?;
    Ok(format!(
        "queued for the next ingest, visible to {}",
        acl.join(", ")
    ))
}

/// Who a remembered text is visible to: `requested` if every entry is one the caller holds, else an error;
/// none requested means the deployment's audience (or just the caller, if it has none).
fn remember_acl(
    audience: &[String],
    who: &Principal,
    requested: Option<&Vec<Value>>,
) -> Result<Vec<String>> {
    let held: Vec<String> = std::iter::once(format!("user:{}", who.user()))
        .chain(who.groups().iter().map(|g| match g.strip_prefix("role:") {
            Some(r) => format!("role:{r}"),
            None => format!("group:{g}"),
        }))
        .collect();
    let acl: Vec<String> = match requested {
        Some(a) if !a.is_empty() => a
            .iter()
            .map(|e| e.as_str().unwrap_or_default().to_string())
            .collect(),
        _ if audience.is_empty() => vec![format!("user:{}", who.user())],
        _ => audience.iter().map(|g| format!("group:{g}")).collect(),
    };
    let held: Vec<String> = held.iter().map(|e| auth::norm_entry(e)).collect();
    match acl.iter().find(|e| !held.contains(&auth::norm_entry(e))) {
        Some(bad) => Err(ToolError(format!(
            "you can't share with {bad}: name only entries you hold"
        ))
        .into()),
        None => Ok(acl),
    }
}

/// `ask_memory`: the SQL `ask` (deploy/gcp/sql/ask.sql) as the caller, answered by Gemini.
async fn ask(session: &Session, store: &Store, who: &Principal, args: &Value) -> Result<String> {
    let q = args["question"].as_str().unwrap_or_default();
    if q.trim().is_empty() {
        return Err(ToolError("question is required".into()).into());
    }
    // ask_memory answers from the caller's own scope.
    let (hits, _, _, _) = facts(
        &Reads::alone(session.clone()),
        store,
        who,
        q,
        15,
        Some(i64::MAX),
        None,
        0,
        &Value::Null,
        false,
        &[],
        None,
        false,
    )
    .await?;
    let mut sources = String::new();
    if args["use_sources"].as_bool().unwrap_or(true) {
        let mut seen = Vec::new();
        for h in &hits {
            for e in h["source_episodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e.as_str())
            {
                if seen.len() < 5 && !seen.contains(&e) {
                    seen.push(e);
                    // the caller's own access applies: an episode they can't see gives no text
                    if let Some(b) = session.episode_body(store, who, e).await? {
                        let text = excerpt(&String::from_utf8_lossy(&b), h["quote"].as_str(), 4000);
                        sources
                            .push_str(&format!("[episode {}]\n{text}\n\n", &e[..e.len().min(12)]));
                    }
                }
            }
        }
    }
    let prompt = format!(
        "Answer the question from the team memory below: facts (JSON, best match first) and, when present, \
         excerpts of the source episodes the facts cite. Use the excerpts for detail and reasons; cite them as \
         [episode <id>]. Be concise and name the people, features and dates involved. If the memory does not \
         answer it, say \"unknown\".\n\nFacts: {}{}\n\nQuestion: {q}",
        Value::from(hits),
        if sources.is_empty() {
            String::new()
        } else {
            format!("\n\nSource excerpts:\n{sources}")
        }
    );
    platform::gemini(&answer_model().unwrap_or_default(), &prompt).await
}

/// At most `max` bytes of `body`: all of it when it fits, else a window centred on the first
/// occurrence of `around` (ASCII case-insensitive), else the start. Cuts are marked with "…".
fn excerpt(body: &str, around: Option<&str>, max: usize) -> String {
    if body.len() <= max {
        return body.to_string();
    }
    let hay = body.to_ascii_lowercase();
    let centre = around
        .map(|q| q.trim().to_ascii_lowercase())
        .filter(|q| !q.is_empty())
        .and_then(|q| hay.find(&q).map(|i| i + q.len() / 2))
        .unwrap_or(max / 2);
    let mut start = centre.saturating_sub(max / 2).min(body.len() - max);
    let mut end = start + max;
    while !body.is_char_boundary(start) {
        start += 1;
    }
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let (pre, post) = (
        if start > 0 { "…" } else { "" },
        if end < body.len() { "…" } else { "" },
    );
    format!("{pre}{}{post}", &body[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn micros(s: &str) -> i64 {
        query::schema::parse_instant(s).unwrap()
    }

    #[test]
    fn names_are_codes_and_identifiers_not_dates_or_hyphenated_words() {
        for w in [
            "AI-VeriSim",
            "AutoDrive",
            "lantern#48",
            "select_organization",
            "PR-2141",
        ] {
            assert!(names_a_thing(w), "{w} names a thing");
        }
        for w in [
            "2023-04-28",
            "2026-04",
            "04/28/2023",
            "6-8",
            "co-lead",
            "post-meeting",
            "checkout-api",
            "owner",
        ] {
            assert!(!names_a_thing(w), "{w} is not a name");
        }
    }

    #[test]
    fn search_dates_read_as_of_a_whole_day_and_rank_against_it() {
        // No dates: the current memory, ranked as of the session's time.
        assert_eq!(
            search_dates(&json!({}), None).unwrap(),
            (Some(i64::MAX), None, vec![])
        );
        // A date as_of covers that whole day, for what holds and for ranking.
        let end_of_day = micros("2025-06-02") - 1;
        let (valid, rank, f) = search_dates(&json!({"as_of": "2025-06-01"}), None).unwrap();
        assert_eq!(
            (valid, rank, f.len()),
            (Some(end_of_day), Some(end_of_day), 0)
        );
        // The connection's as_of applies when the call names none; the call's own wins.
        let conn = search_dates(&json!({}), Some("2028-01-01")).unwrap();
        assert_eq!(conn.0, Some(micros("2028-01-02") - 1));
        let own = search_dates(&json!({"as_of": "2025-06-01"}), Some("2028-01-01")).unwrap();
        assert_eq!(own.0, Some(end_of_day));
        // An RFC 3339 time is that instant.
        let t = search_dates(&json!({"as_of": "2025-06-01T12:00:00Z"}), None).unwrap();
        assert_eq!(t.0, Some(micros("2025-06-01T12:00:00Z")));
    }

    #[test]
    fn search_dates_window_keeps_what_was_first_stated_in_it() {
        let (valid, rank, f) = search_dates(
            &json!({"start_date": "2023-02-01", "end_date": "2023-02-28"}),
            None,
        )
        .unwrap();
        // What was said then, superseded or not, ranked as of the window's end.
        assert_eq!(valid, None);
        assert_eq!(rank, Some(micros("2023-03-01") - 1));
        let (from, to) = (micros("2023-02-01"), micros("2023-03-01") - 1);
        assert_eq!(
            f,
            vec![
                search::Filter::Cmp(
                    search::Col::ValidFrom,
                    search::Op::Ge,
                    search::Lit::Int(from)
                ),
                search::Filter::Cmp(search::Col::ValidFrom, search::Op::Le, search::Lit::Int(to)),
            ]
        );
        // With as_of too: what held at as_of, of what was stated in the window.
        let (valid, rank, _) = search_dates(
            &json!({"start_date": "2023-02-01", "end_date": "2023-02-28", "as_of": "2024-01-01"}),
            None,
        )
        .unwrap();
        assert_eq!(
            (valid, rank),
            (
                Some(micros("2024-01-02") - 1),
                Some(micros("2024-01-02") - 1)
            )
        );
    }

    #[test]
    fn search_dates_refuse_what_is_not_a_date_or_a_reversed_window() {
        for args in [
            json!({"as_of": "last tuesday"}),
            json!({"start_date": "2023-13-01"}),
            json!({"start_date": "2023-03-01", "end_date": "2023-02-01"}),
        ] {
            let e = search_dates(&args, None).unwrap_err();
            assert!(e.downcast_ref::<ToolError>().is_some(), "{args}: {e:#}");
        }
    }

    #[test]
    fn a_throttled_or_failing_catalog_is_upstream() {
        // As the REST catalog reports Google's 429 while the directory loads.
        let throttled = iceberg::Error::new(
            iceberg::ErrorKind::Unexpected,
            "Received response with unexpected status code",
        )
        .with_context("status", "429 Too Many Requests");
        assert!(upstream_failure(
            &anyhow::Error::new(throttled).context("directory")
        ));
        let down = iceberg::Error::new(iceberg::ErrorKind::Unexpected, "x")
            .with_context("status", "503 Service Unavailable");
        assert!(upstream_failure(&down.into()));
        let denied = iceberg::Error::new(iceberg::ErrorKind::Unexpected, "x")
            .with_context("status", "403 Forbidden");
        assert!(!upstream_failure(&denied.into()));
    }

    #[test]
    fn a_bad_credential_is_not_upstream() {
        assert!(!upstream_failure(&anyhow::anyhow!(
            "the token's email is not verified"
        )));
        assert!(!upstream_failure(&anyhow::anyhow!(
            "api key k1 was revoked from the directory"
        )));
    }

    #[tokio::test]
    async fn an_unreachable_tenant_is_upstream() {
        let e = reqwest::Client::new()
            .get("http://127.0.0.1:9/userinfo")
            .send()
            .await
            .context("the tenant's userinfo endpoint")
            .unwrap_err();
        assert!(upstream_failure(&e));
    }
}
