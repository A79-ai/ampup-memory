//! What a deployment may tell the control plane: the telemetry contract.
//!
//! A deployment runs in the customer's account and holds their memory. Like ClickHouse BYOC's state
//! exporter, billing scraper and AlertManager, it sends bounded channels out and nothing else: `state`
//! (how the deployment is: version, health, index lag), `inventory` (how much it holds: counts of
//! scopes, episodes by type and by connector, facts, and schemas) and `alerts` (which of a fixed set of
//! alerts the engine raised on its own metrics, how bad, since when; `crate::alerts`) and `usage` (an hour's
//! counters for credits and billing; `crate::usage`) and `advice` (how the advice served in agents' sessions
//! worked out: counts per note, the note named by an id salted with the deployment's own secret, so it can be
//! followed over time and never read or guessed; `crate::sessions`). Never sent: fact, episode or passage
//! text, a query, a source, an entity, predicate or schema name, an org, team, scope or user name, a
//! key, a log line, an advice note or its situation, a session's context, conversation or transcript. The full Prometheus set (`/metrics`) stays in the account too: its labels carry org
//! names.
//!
//! The contract is these types. Every field is a number, a time, a version, or a value from a closed
//! set the engine owns; none holds caller text, so a payload can't carry what it has no field for. The
//! control plane reads them with `deny_unknown_fields`, so a field outside the contract is refused,
//! not stored. `memstore telemetry schema` prints the JSON schema; `GET /telemetry` (admin key) shows
//! what this server would send now.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The contract's version: raised when a field is added or its meaning changes. 2 added `inventory`,
/// 3 `alerts`, 4 `usage`, 5 `advice`.
pub const CONTRACT: u32 = 5;

/// One payload a deployment sends.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    /// [`CONTRACT`] as the sender knew it.
    pub contract: u32,
    /// The deployment's id: assigned by the control plane at enrollment (`unenrolled` before).
    pub deployment: DeploymentId,
    /// When the payload was made (RFC 3339, UTC).
    pub sent_at: chrono::DateTime<chrono::Utc>,
    pub payload: Payload,
}

/// The channel and its body.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "channel",
    content = "body",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Payload {
    State(State),
    Inventory(Inventory),
    Alerts(Alerts),
    Usage(Usage),
    Advice(Advice),
}

/// A deployment id: lowercase letters, digits and `-`, 1 to 64 of them. The control plane mints it;
/// the format keeps an operator from putting a customer's name in by hand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "DeploymentIdSchema")]
pub struct DeploymentId(String);

#[derive(JsonSchema)]
#[schemars(transparent)]
#[allow(dead_code)]
struct DeploymentIdSchema(#[schemars(regex(pattern = r"^[a-z0-9-]{1,64}$"))] String);

impl DeploymentId {
    pub const UNENROLLED: &str = "unenrolled";

    /// The id in `MEMSTORE_DEPLOYMENT_CREDENTIAL` (what `memstore deployment enroll` wrote), else
    /// `MEMSTORE_DEPLOYMENT_ID`, else `unenrolled`. Both set: they must agree.
    pub fn from_env() -> anyhow::Result<Self> {
        let named = std::env::var("MEMSTORE_DEPLOYMENT_ID")
            .ok()
            .map(Self::try_from)
            .transpose()?;
        let Ok(path) = std::env::var("MEMSTORE_DEPLOYMENT_CREDENTIAL") else {
            return Ok(named.unwrap_or_else(|| Self(Self::UNENROLLED.into())));
        };
        let enrolled = crate::deployment::Credential::load(path.as_ref())?.deployment;
        anyhow::ensure!(
            named.is_none_or(|n| n == enrolled),
            "MEMSTORE_DEPLOYMENT_ID isn't the id enrolled in MEMSTORE_DEPLOYMENT_CREDENTIAL ({})",
            enrolled.0
        );
        Ok(enrolled)
    }
}

impl TryFrom<String> for DeploymentId {
    type Error = anyhow::Error;
    fn try_from(v: String) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !v.is_empty()
                && v.len() <= 64
                && v.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "a deployment id is 1 to 64 of a-z, 0-9 and -"
        );
        Ok(Self(v))
    }
}

impl DeploymentId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<DeploymentId> for String {
    fn from(d: DeploymentId) -> String {
        d.0
    }
}

/// A version: digits, letters, `.`, `+` and `-`, 1 to 32 of them (never free text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "EngineVersionSchema")]
pub struct EngineVersion(String);

#[derive(JsonSchema)]
#[schemars(transparent)]
#[allow(dead_code)]
struct EngineVersionSchema(#[schemars(regex(pattern = r"^[0-9A-Za-z.+-]{1,32}$"))] String);

impl EngineVersion {
    /// This engine's.
    pub fn this() -> Self {
        Self(env!("CARGO_PKG_VERSION").into())
    }
}

impl TryFrom<String> for EngineVersion {
    type Error = anyhow::Error;
    fn try_from(v: String) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !v.is_empty()
                && v.len() <= 32
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b)),
            "a version is 1 to 32 of A-Z, a-z, 0-9, ., + and -"
        );
        Ok(Self(v))
    }
}

impl From<EngineVersion> for String {
    fn from(v: EngineVersion) -> String {
        v.0
    }
}

/// How the deployment is: sent every heartbeat and on each change.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// The engine's version (the crate's).
    pub engine_version: EngineVersion,
    /// The directory change format this engine writes.
    pub directory_event_version: i64,
    /// The catalog it runs on.
    pub platform: Platform,
    pub uptime_seconds: u64,
    pub health: Health,
    /// Why it isn't `ok` (empty when it is).
    pub conditions: Vec<Condition>,
    /// Seconds since the last index update that brought every served scope up to date started.
    pub index_lag_seconds: u64,
    /// Index updates that failed since the server started.
    pub index_failures: u64,
}

/// `MEMSTORE_PLATFORM`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Local,
    Rest,
    Gcp,
    Snowflake,
    Databricks,
    Other,
}

impl Platform {
    pub fn from_env() -> Self {
        match std::env::var("MEMSTORE_PLATFORM").as_deref() {
            Ok("local") => Platform::Local,
            Ok("rest") => Platform::Rest,
            Ok("gcp") => Platform::Gcp,
            Ok("snowflake") => Platform::Snowflake,
            Ok("databricks") => Platform::Databricks,
            _ => Platform::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Ok,
    Degraded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    /// The directory log holds a change newer than this engine reads: it serves the directory as of
    /// the change before and refuses directory writes until upgraded.
    DirectoryBlocked,
}

impl State {
    /// The health its conditions add up to.
    pub fn health_of(conditions: &[Condition]) -> Health {
        if conditions.is_empty() {
            Health::Ok
        } else {
            Health::Degraded
        }
    }
}

/// How much the deployment holds, summed over every scope in its catalog: sent hourly. Counts only, and
/// every map key is from a closed set the engine owns (a key outside it is refused), so no source,
/// org or schema name can ride along. A key whose count is 0 is left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub scopes: Scopes,
    /// Episode rows stored, from each table's snapshot summary.
    pub episodes: u64,
    /// Fact rows stored, superseded versions included, from each table's snapshot summary.
    pub facts: u64,
    /// Episode rows by their type ([`EpisodeKind::of`]).
    pub episodes_by_type: Counts<EpisodeKind>,
    /// Episode rows by the connector their source names ([`Connector::of`]).
    pub episodes_by_connector: Counts<Connector>,
    pub schemas: Schemas,
}

/// Counts keyed by a closed set: a key outside it fails to read, and the schema says so.
pub type Counts<K> = std::collections::BTreeMap<K, u64>;

/// The scopes in the catalog, by kind.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Scopes {
    pub orgs: u64,
    pub teams: u64,
    pub users: u64,
}

/// The schemas scopes run on (on main), and what they declare in all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Schemas {
    /// Scopes on a built-in schema, unchanged.
    pub builtin: Counts<BuiltinSchema>,
    /// Scopes on any other schema (its name is never sent).
    pub custom: u64,
    /// Scopes without a schema.
    pub none: u64,
    /// Types, predicates and metrics declared, summed over every scope's schema.
    pub types: u64,
    pub predicates: u64,
    pub metrics: u64,
}

/// The schemas in `schemas/` (`query::schema::BUILTIN`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinSchema {
    Sales,
    Engineering,
    Corpus,
}

impl BuiltinSchema {
    /// The built-in `s` is: named as one and declaring what it declares. A schema that took a built-in's
    /// name and changed it is custom.
    pub fn of(s: &crate::query::schema::Schema) -> Option<Self> {
        let b = serde_json::from_value(serde_json::Value::String(s.name.clone())).ok()?;
        let shipped =
            crate::query::schema::Schema::parse(crate::query::schema::builtin(&s.name)?).ok()?;
        (s.types == shipped.types && s.metrics == shipped.metrics).then_some(b)
    }
}

/// An episode's type (`episode_types`); `engine` for goals and what is compiled for them
/// (`episode_types::ENGINE_SOURCES`); `untyped` when no type claims the source (written before types,
/// or into the catalog by hand). Variants carry no doc comment: with one, the schema can't close the
/// map keys to this set.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeKind {
    SalesCall,
    SlackThread,
    Email,
    CrmUpdate,
    Doc,
    Engine,
    Untyped,
}

impl EpisodeKind {
    /// The kind of an episode with this source: the type that claims it, as `episode_types::of` picks.
    pub fn of(source: &str) -> Self {
        if crate::episode_types::engine_source(source) {
            return EpisodeKind::Engine;
        }
        crate::episode_types::all()
            .iter()
            .find(|t| t.source_prefixes().iter().any(|p| source.starts_with(p)))
            .and_then(|t| serde_json::from_value(serde_json::Value::String(t.name().into())).ok())
            .unwrap_or(EpisodeKind::Untyped)
    }
}

/// Where an episode came from, by the longest known prefix of its source ([`Connector::PREFIXES`]);
/// anything else is `other`. `agent_memory` is an agent's note (`/remember`, MCP `remember_memory`),
/// `engine` a goal or what is compiled for it. No doc comments on variants, as for [`EpisodeKind`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Connector {
    Slack,
    Github,
    Ampup,
    Gong,
    Zoom,
    Recall,
    Meeting,
    Hubspot,
    Salesforce,
    DynamicsCrm,
    Crm,
    Gmail,
    Outlook,
    Email,
    Granola,
    Doc,
    Note,
    AgentMemory,
    Engine,
    Other,
}

impl Connector {
    /// Source prefixes and the connector each names. Case matters, as it does for episode types.
    pub const PREFIXES: &[(&str, Connector)] = &[
        ("slack:", Connector::Slack),
        ("github:", Connector::Github),
        ("ampup:", Connector::Ampup),
        ("gong:", Connector::Gong),
        ("zoom:", Connector::Zoom),
        ("recall:", Connector::Recall),
        ("meeting:", Connector::Meeting),
        ("hubspot:", Connector::Hubspot),
        ("salesforce:", Connector::Salesforce),
        ("dynamicsCRM:", Connector::DynamicsCrm),
        ("crm:", Connector::Crm),
        ("gmail:", Connector::Gmail),
        ("outlook:", Connector::Outlook),
        ("email:", Connector::Email),
        ("granola:", Connector::Granola),
        ("doc:", Connector::Doc),
        ("note:", Connector::Note),
        ("mcp:remember_memory:", Connector::AgentMemory),
        ("goal:", Connector::Engine),
        ("compile:", Connector::Engine),
    ];

    pub fn of(source: &str) -> Self {
        Self::PREFIXES
            .iter()
            .filter(|(p, _)| source.starts_with(p))
            .max_by_key(|(p, _)| p.len())
            .map_or(Connector::Other, |(_, c)| *c)
    }
}

/// Alerts the engine raised or cleared on its own metrics (`crate::alerts`): 1 to [`Alerts::MAX`] events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "AlertsFields")]
#[schemars(with = "AlertsFields")]
pub struct Alerts {
    pub events: Vec<AlertEvent>,
}

impl Alerts {
    /// Most events one payload carries.
    pub const MAX: usize = 64;
}

/// [`Alerts`] as read, checked into one.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "Alerts")]
struct AlertsFields {
    #[schemars(length(min = 1, max = 64))]
    events: Vec<AlertEvent>,
}

impl TryFrom<AlertsFields> for Alerts {
    type Error = String;
    fn try_from(a: AlertsFields) -> Result<Self, String> {
        if a.events.is_empty() || a.events.len() > Alerts::MAX {
            return Err(format!("alerts carry 1 to {} events", Alerts::MAX));
        }
        Ok(Alerts { events: a.events })
    }
}

/// One alert's change: sent when it fires, on each change of severity and every few evaluations while it
/// fires (its count growing), and once when it resolves. An alert is the same one for as long as it fires:
/// `name` and `started_at` name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "AlertEventFields")]
#[schemars(with = "AlertEventFields")]
pub struct AlertEvent {
    pub name: AlertName,
    pub severity: Severity,
    pub state: AlertState,
    /// When its condition began to hold (RFC 3339, UTC, whole seconds).
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// When it stopped holding: present when, and only when, it is resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The evaluations its condition has held for so far.
    pub count: u64,
}

/// [`AlertEvent`] as read, checked into one: `ended_at` with `resolved` and never without.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AlertEvent", transform = ended_at_iff_resolved)]
struct AlertEventFields {
    name: AlertName,
    severity: Severity,
    state: AlertState,
    /// When its condition began to hold (RFC 3339).
    started_at: chrono::DateTime<chrono::Utc>,
    /// When it stopped holding (RFC 3339): present when, and only when, `state` is `resolved`.
    #[serde(default, deserialize_with = "present_time")]
    #[schemars(with = "chrono::DateTime<chrono::Utc>")]
    ended_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The evaluations its condition has held for so far.
    count: u64,
}

/// A time that is there: `null` is refused, as an absent field is the only way to say none.
fn present_time<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, D::Error> {
    chrono::DateTime::<chrono::Utc>::deserialize(d).map(Some)
}

fn ended_at_iff_resolved(s: &mut schemars::Schema) {
    s.insert(
        "if".into(),
        serde_json::json!({"properties": {"state": {"const": "resolved"}}}),
    );
    s.insert("then".into(), serde_json::json!({"required": ["ended_at"]}));
    s.insert(
        "else".into(),
        serde_json::json!({"not": {"required": ["ended_at"]}}),
    );
}

impl TryFrom<AlertEventFields> for AlertEvent {
    type Error = &'static str;
    fn try_from(f: AlertEventFields) -> Result<Self, Self::Error> {
        if (f.state == AlertState::Resolved) != f.ended_at.is_some() {
            return Err("a resolved alert has ended_at, and only a resolved one");
        }
        Ok(AlertEvent {
            name: f.name,
            severity: f.severity,
            state: f.state,
            started_at: f.started_at,
            ended_at: f.ended_at,
            count: f.count,
        })
    }
}

/// The alerts the engine evaluates (`crate::alerts` holds their rules). No doc comments on variants, as
/// for [`EpisodeKind`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub enum AlertName {
    #[serde(rename = "http_5xx_rate")]
    Http5xxRate,
    #[serde(rename = "p99_latency")]
    P99Latency,
    #[serde(rename = "disk_usage")]
    DiskUsage,
    #[serde(rename = "directory_blocked")]
    DirectoryBlocked,
    #[serde(rename = "extraction_backlog")]
    ExtractionBacklog,
    #[serde(rename = "store_commit_failures")]
    StoreCommitFailures,
}

impl AlertName {
    pub const ALL: [AlertName; 6] = [
        AlertName::Http5xxRate,
        AlertName::P99Latency,
        AlertName::DiskUsage,
        AlertName::DirectoryBlocked,
        AlertName::ExtractionBacklog,
        AlertName::StoreCommitFailures,
    ];

    /// Its name on the wire and on `/metrics`.
    pub fn as_str(self) -> &'static str {
        match self {
            AlertName::Http5xxRate => "http_5xx_rate",
            AlertName::P99Latency => "p99_latency",
            AlertName::DiskUsage => "disk_usage",
            AlertName::DirectoryBlocked => "directory_blocked",
            AlertName::ExtractionBacklog => "extraction_backlog",
            AlertName::StoreCommitFailures => "store_commit_failures",
        }
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warning,
    Critical,
}

impl Severity {
    pub const ALL: [Severity; 2] = [Severity::Warning, Severity::Critical];

    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Warning => "warning",
            Severity::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlertState {
    Firing,
    Resolved,
}

/// One hour of the deployment's use (`crate::usage`), the hour named by its start. The hour's counters are
/// sent as they stand, again as they grow, and once more after the hour ends: each send replaces the last
/// for that hour on the control plane, so a resent hour is never counted twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "UsageFields")]
#[schemars(with = "UsageFields")]
pub struct Usage {
    /// The hour's start (UTC, on the hour).
    pub hour: chrono::DateTime<chrono::Utc>,
    pub counters: UsageCounters,
}

/// [`Usage`] as read, checked into one: `hour` on an hour's start.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "Usage")]
struct UsageFields {
    /// The hour's start (RFC 3339, UTC, minutes, seconds and fractions all zero).
    hour: chrono::DateTime<chrono::Utc>,
    counters: UsageCounters,
}

impl TryFrom<UsageFields> for Usage {
    type Error = &'static str;
    fn try_from(f: UsageFields) -> Result<Self, Self::Error> {
        if !Usage::on_the_hour(f.hour) {
            return Err("usage names an hour by its start: minutes, seconds and fractions zero");
        }
        Ok(Usage {
            hour: f.hour,
            counters: f.counters,
        })
    }
}

impl Usage {
    /// Whether `t` is an hour's start.
    pub fn on_the_hour(t: chrono::DateTime<chrono::Utc>) -> bool {
        use chrono::Timelike;
        t.minute() == 0 && t.second() == 0 && t.nanosecond() == 0
    }
}

/// What one hour counted. Operations are counted when they are served; `facts_stored` and `storage_bytes`
/// are gauges, as last measured while the hour ran; `active_seats` counts distinct callers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsageCounters {
    /// Searches: `/search`, `/query`, MCP `search_memory` and `query_memory`.
    pub searches: u64,
    /// `ask_memory` answers, on a model key that isn't the customer's own.
    pub asks: u64,
    /// `ask_memory` answers on the customer's own model key (`MEMSTORE_BYOK=on`).
    pub asks_byok: u64,
    /// Episodes ingested through `/ingest`.
    pub ingested_episodes: u64,
    /// Started 4 KB blocks of those episodes' bodies: `ceil(bytes / 4096)` each.
    pub ingested_units: u64,
    /// An agent's turns remembered: `/remember` and MCP `remember_memory`.
    pub turns: u64,
    /// Reads by id: `/episode`, `/document`, `/browse`, MCP `get_episode` and `get_entity`.
    pub reads: u64,
    /// Fact rows stored, as last measured in the hour.
    pub facts_stored: u64,
    /// Bytes of the episode and fact tables' data files, as last measured in the hour.
    pub storage_bytes: u64,
    /// Distinct callers of the operations above in the hour.
    pub active_seats: u64,
    /// Tokens the extraction model read and wrote, by its family ([`ModelFamily::of`]).
    pub extraction_tokens: Counts<ModelFamily>,
}

/// A model's family, from its name ([`ModelFamily::of`]). No doc comments on variants, as for
/// [`EpisodeKind`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelFamily {
    Claude,
    Gpt,
    Gemini,
    Llama,
    Mistral,
    Other,
}

impl ModelFamily {
    /// The family of a model as a provider names it: `anthropic/claude-haiku-5.5`,
    /// `us.anthropic.claude-…` (Bedrock), `gpt-5-mini`, `openai/o3`, `google/gemini-2.5-flash`,
    /// `meta-llama/llama-4`, `mistralai/mixtral-8x22b`. Anything else is `other`.
    pub fn of(model: &str) -> Self {
        let m = model.to_ascii_lowercase();
        let name = m.rsplit('/').next().unwrap_or(&m);
        let o_series = |n: &str| {
            n.strip_prefix('o')
                .and_then(|r| r.chars().next())
                .is_some_and(|c| c.is_ascii_digit())
        };
        if m.contains("claude") {
            ModelFamily::Claude
        } else if m.contains("gpt") || m.starts_with("openai/") || o_series(name) {
            ModelFamily::Gpt
        } else if m.contains("gemini") {
            ModelFamily::Gemini
        } else if m.contains("llama") {
            ModelFamily::Llama
        } else if ["mistral", "mixtral", "codestral", "ministral", "pixtral"]
            .iter()
            .any(|f| m.contains(f))
        {
            ModelFamily::Mistral
        } else {
            ModelFamily::Other
        }
    }
}

/// What the control plane says the deployment may do now, in its answer to telemetry. Not part of what a
/// deployment sends; read leniently (a field it adds later is ignored), and an answer without `limits`
/// changes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub ingest: Gate,
    pub ask: Gate,
    /// Why, when something is stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    #[default]
    Ok,
    Stopped,
}

impl Limits {
    /// Longest reason kept: it is shown to callers, and the control plane's text is bounded here.
    pub const MAX_REASON: usize = 300;

    /// The `limits` in a telemetry answer: `None` when it has none, or none that reads as limits.
    pub fn in_answer(body: &serde_json::Value) -> Option<Self> {
        let v = body.get("limits").filter(|v| !v.is_null())?;
        match serde_json::from_value::<Limits>(v.clone()) {
            Ok(mut l) => {
                l.reason = l.reason.map(|r| {
                    let r: String = r.chars().filter(|c| !c.is_control()).collect();
                    r.chars().take(Self::MAX_REASON).collect()
                });
                Some(l)
            }
            Err(e) => {
                eprintln!("telemetry: the control plane's limits don't read ({e}); unchanged");
                None
            }
        }
    }

    /// Why `what` is stopped, for the caller refused.
    pub fn refusal(&self, what: &str) -> String {
        match self.reason.as_deref().filter(|r| !r.trim().is_empty()) {
            Some(r) => format!("{what} is stopped for this deployment: {r}"),
            None => format!("{what} is stopped for this deployment by its plan's limits"),
        }
    }
}

/// What `store` holds now, as [`Inventory`]. Totals come from each table's snapshot summary (no data
/// read); the counts by type and connector read the episodes' `source` column alone, every scope's.
pub async fn inventory(store: &crate::Store) -> anyhow::Result<Inventory> {
    Ok(holdings(store).await?.0)
}

/// [`inventory`], and the bytes of every scope's episode and fact data files (from the same snapshot
/// summaries): what `usage` reports as `storage_bytes`.
pub async fn holdings(store: &crate::Store) -> anyhow::Result<(Inventory, u64)> {
    use crate::Scope;
    let mut inv = Inventory::default();
    let mut bytes = 0;
    for scope in store.scopes().await? {
        match scope {
            Scope::Org | Scope::NamedOrg(_) => inv.scopes.orgs += 1,
            Scope::Team(_) => inv.scopes.teams += 1,
            Scope::User(_) => inv.scopes.users += 1,
        }
        let ns = scope.namespace();
        let (episodes, episode_bytes) = store.snapshot_totals(&ns, crate::EPISODES).await?;
        let (facts, fact_bytes) = store.snapshot_totals(&ns, crate::FACTS).await?;
        inv.episodes += episodes;
        inv.facts += facts;
        bytes += episode_bytes + fact_bytes;
        let ident = iceberg::TableIdent::new(
            iceberg::NamespaceIdent::new(ns.clone()),
            crate::EPISODES.into(),
        );
        if store.has_table(&ident).await? {
            let table = store.catalog().load_table(&ident).await?;
            for b in crate::scan_rows(&table, Some(&["source"]), None).await? {
                for source in crate::strings(&b, "source") {
                    *inv.episodes_by_type
                        .entry(EpisodeKind::of(&source))
                        .or_default() += 1;
                    *inv.episodes_by_connector
                        .entry(Connector::of(&source))
                        .or_default() += 1;
                }
            }
        }
        match store.schema(&scope, crate::MAIN).await? {
            None => inv.schemas.none += 1,
            Some(s) => {
                match BuiltinSchema::of(&s) {
                    Some(b) => *inv.schemas.builtin.entry(b).or_default() += 1,
                    None => inv.schemas.custom += 1,
                }
                inv.schemas.types += s.types.len() as u64;
                inv.schemas.predicates += s
                    .types
                    .values()
                    .map(|t| t.predicates.len() as u64)
                    .sum::<u64>();
                inv.schemas.metrics += s.metrics.len() as u64;
            }
        }
    }
    Ok((inv, bytes))
}

/// How the advice served in agents' sessions worked out (`crate::sessions`), over every scope, as it stands:
/// sent with the inventory, each send replacing the last. Notes are named by [`NoteId`] alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "AdviceFields")]
#[schemars(with = "AdviceFields")]
pub struct Advice {
    pub sessions: SessionTotals,
    /// Sessions by the client they ran in ([`Harness::of`]).
    pub sessions_by_harness: Counts<Harness>,
    /// The notes served or withheld in a judged session, the most served first: at most [`Advice::MAX`].
    pub notes: Vec<NoteOutcomes>,
}

impl Advice {
    /// Most notes one payload carries.
    pub const MAX: usize = 500;
}

/// [`Advice`] as read, checked into one.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "Advice")]
struct AdviceFields {
    sessions: SessionTotals,
    sessions_by_harness: Counts<Harness>,
    #[schemars(length(max = 500))]
    notes: Vec<NoteOutcomes>,
}

impl TryFrom<AdviceFields> for Advice {
    type Error = String;
    fn try_from(a: AdviceFields) -> Result<Self, String> {
        if a.notes.len() > Advice::MAX {
            return Err(format!("advice carries at most {} notes", Advice::MAX));
        }
        Ok(Advice {
            sessions: a.sessions,
            sessions_by_harness: a.sessions_by_harness,
            notes: a.notes,
        })
    }
}

/// Sessions by how they stand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionTotals {
    pub started: u64,
    pub open: u64,
    /// Ended by the agent (`end_session`, or its hook).
    pub ended_by_agent: u64,
    /// Ended by the server once idle: an agent that never called `end_session`.
    pub ended_idle: u64,
    pub judged: u64,
    /// Ended, but the judge failed.
    pub unscored: u64,
    /// In the holdout arm (advice routed but withheld).
    pub holdout: u64,
}

/// The client a session ran in, from the harness it named. No doc comments on variants, as for
/// [`EpisodeKind`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    ClaudeCode,
    Codex,
    Gemini,
    Cursor,
    Copilot,
    ClaudeAi,
    Chatgpt,
    Mcp,
    Other,
}

impl Harness {
    /// The harness a session named (`start_session`'s `harness`, free text): one of the set, else `other`.
    pub fn of(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "claude-code" | "claude" => Harness::ClaudeCode,
            "codex" => Harness::Codex,
            "gemini" => Harness::Gemini,
            "cursor" => Harness::Cursor,
            "copilot" | "vscode" | "vs-code" => Harness::Copilot,
            "claude-ai" | "claude.ai" | "claude-desktop" => Harness::ClaudeAi,
            "chatgpt" | "openai" => Harness::Chatgpt,
            "mcp" => Harness::Mcp,
            _ => Harness::Other,
        }
    }
}

/// One note's sessions: every judged session it was served in (with what the judge said) or withheld from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoteOutcomes {
    pub note: NoteId,
    /// Distinct people among those sessions.
    pub people: u64,
    pub served: u64,
    pub applied: u64,
    pub helped: u64,
    pub not_helped: u64,
    pub served_succeeded: u64,
    pub served_failed: u64,
    pub withheld: u64,
    pub withheld_succeeded: u64,
    pub withheld_failed: u64,
}

/// A note's id: 16 lowercase hex digits, the start of a SHA-256 over the deployment's own secret, the scope
/// and the note's situation ([`NoteId::of`]). The same note keeps its id from one send to the next; the
/// control plane can't read the situation out of it, or test a guess against it.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "NoteIdSchema")]
pub struct NoteId(String);

#[derive(JsonSchema)]
#[schemars(transparent)]
#[allow(dead_code)]
struct NoteIdSchema(#[schemars(regex(pattern = r"^[0-9a-f]{16}$"))] String);

impl NoteId {
    /// The id of `situation`'s note in the scope whose namespace is `ns`, salted with `salt`.
    pub fn of(salt: &[u8; 32], ns: &str, situation: &str) -> Self {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        h.update(salt);
        h.update(ns.as_bytes());
        h.update(b"\0");
        h.update(situation.as_bytes());
        let d = h.finalize();
        Self(d[..8].iter().map(|b| format!("{b:02x}")).collect())
    }

    /// The salt note ids are made with: the enrolled deployment's own (`crate::deployment::Credential::salt`),
    /// else one of this process's alone (a server that isn't enrolled sends nothing).
    pub fn salt() -> [u8; 32] {
        static OWN: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
        std::env::var("MEMSTORE_DEPLOYMENT_CREDENTIAL")
            .ok()
            .and_then(|p| crate::deployment::Credential::load(p.as_ref()).ok())
            .and_then(|c| c.salt("advice note ids").ok())
            .unwrap_or_else(|| {
                *OWN.get_or_init(|| {
                    let mut s = [0; 32];
                    s[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
                    s[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
                    s
                })
            })
    }
}

impl TryFrom<String> for NoteId {
    type Error = anyhow::Error;
    fn try_from(v: String) -> anyhow::Result<Self> {
        anyhow::ensure!(
            v.len() == 16 && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "a note id is 16 lowercase hex digits"
        );
        Ok(Self(v))
    }
}

impl From<NoteId> for String {
    fn from(n: NoteId) -> String {
        n.0
    }
}

/// How the advice served in `store`'s sessions worked out, every scope's, as [`Advice`]: note ids salted
/// with `salt`.
pub async fn advice(store: &crate::Store, salt: &[u8; 32]) -> anyhow::Result<Advice> {
    let mut a = Advice::default();
    for scope in store.scopes().await? {
        let o = crate::sessions::outcomes(store, &scope).await?;
        let t = &mut a.sessions;
        t.started += o.started;
        t.open += o.open;
        t.ended_by_agent += o.ended_by_agent;
        t.ended_idle += o.ended_idle;
        t.judged += o.judged;
        t.unscored += o.unscored;
        t.holdout += o.holdout;
        for (h, n) in o.by_harness {
            *a.sessions_by_harness.entry(Harness::of(&h)).or_default() += n;
        }
        let ns = scope.namespace();
        for (situation, (n, people)) in o.notes {
            a.notes.push(NoteOutcomes {
                note: NoteId::of(salt, &ns, &situation),
                people: people.len() as u64,
                served: n.served as u64,
                applied: n.applied as u64,
                helped: n.helped as u64,
                not_helped: n.not_helped as u64,
                served_succeeded: n.served_succeeded as u64,
                served_failed: n.served_failed as u64,
                withheld: n.withheld as u64,
                withheld_succeeded: n.withheld_succeeded as u64,
                withheld_failed: n.withheld_failed as u64,
            });
        }
    }
    a.notes.sort_by(|x, y| {
        (y.served + y.withheld)
            .cmp(&(x.served + x.withheld))
            .then(x.note.cmp(&y.note))
    });
    a.notes.truncate(Advice::MAX);
    Ok(a)
}

/// Check payloads against the contract, one JSON object per line (a mirror file, or what a
/// deployment sent): the number that hold to it, or the first line that doesn't and why.
pub fn check(jsonl: &str) -> anyhow::Result<usize> {
    let mut n = 0;
    for (i, line) in jsonl
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let e: Envelope = serde_json::from_str(line)
            .map_err(|e| anyhow::anyhow!("line {}: outside the contract: {e}", i + 1))?;
        anyhow::ensure!(
            e.contract <= CONTRACT,
            "line {}: contract {} is newer than this engine's ({CONTRACT})",
            i + 1,
            e.contract
        );
        n += 1;
    }
    Ok(n)
}

/// The contract's JSON schema.
pub fn schema() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(Envelope)).expect("a schema serializes")
}

/// Where payloads wait to be sent, and the customer's own copy of each.
///
/// Every payload is appended to the mirror (`telemetry.jsonl`, the customer's record of everything
/// that leaves) and to the spool before any attempt to send it. The spool is sent in batches and
/// keeps what the control plane hasn't taken, so an unreachable control plane loses nothing and stops
/// nothing: the server goes on serving, and the spool drains when it's back.
use anyhow::Context as _;

pub struct Outbox {
    credential: std::path::PathBuf,
    mirror: std::path::PathBuf,
    spool: std::path::PathBuf,
    /// The last `limits` the control plane answered with (`telemetry.limits.json`, beside the spool), so
    /// a restart keeps them until the next answer.
    limits: std::path::PathBuf,
    /// Limits answered since [`Outbox::take_limits`] last looked.
    answered: std::sync::Mutex<Option<Limits>>,
}

/// Most payloads the spool keeps (the oldest go first): a day of heartbeats a minute apart.
pub const SPOOL_MAX: usize = 1440;
/// Most payloads one request carries: the control plane takes at most 100.
pub const BATCH_MAX: usize = 100;
/// The mirror is rolled over to `.1` past this size.
pub const MIRROR_MAX_BYTES: u64 = 10 << 20;

impl Outbox {
    /// Exporting: on when `MEMSTORE_DEPLOYMENT_CREDENTIAL` is set, unless `MEMSTORE_TELEMETRY=off`.
    /// The mirror is `MEMSTORE_TELEMETRY_MIRROR`, else `telemetry.jsonl` beside the credential.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let Ok(credential) = std::env::var("MEMSTORE_DEPLOYMENT_CREDENTIAL") else {
            return Ok(None);
        };
        match std::env::var("MEMSTORE_TELEMETRY").as_deref() {
            Ok("off") => return Ok(None),
            Ok("on") | Err(_) => {}
            Ok(v) => anyhow::bail!("MEMSTORE_TELEMETRY is on or off, not {v}"),
        }
        let mirror = std::env::var("MEMSTORE_TELEMETRY_MIRROR")
            .ok()
            .map(Into::into);
        Ok(Some(Self::at(credential.into(), mirror)))
    }

    /// The outbox for `credential`. The mirror is `mirror`, else `telemetry.jsonl` beside the credential,
    /// and the spool sits beside the mirror: both are written on every payload, so a credential mounted
    /// read-only (a Kubernetes secret) only needs a writable mirror path.
    pub fn at(credential: std::path::PathBuf, mirror: Option<std::path::PathBuf>) -> Self {
        let beside = |p: &std::path::Path, name: &str| {
            p.parent()
                .map_or_else(|| std::path::PathBuf::from("."), |d| d.to_path_buf())
                .join(name)
        };
        let mirror = mirror.unwrap_or_else(|| beside(&credential, "telemetry.jsonl"));
        Outbox {
            spool: beside(&mirror, "telemetry.spool.jsonl"),
            limits: beside(&mirror, "telemetry.limits.json"),
            answered: Default::default(),
            credential,
            mirror,
        }
    }

    pub fn spool(&self) -> &std::path::Path {
        &self.spool
    }

    pub fn mirror(&self) -> &std::path::Path {
        &self.mirror
    }

    /// Queue `e`: into the mirror, then the spool.
    pub fn record(&self, e: &Envelope) -> anyhow::Result<()> {
        let line = self.mirrored(e)?;
        let mut lines = self.spooled()?;
        lines.push(line.trim_end().to_string());
        let keep = lines.len().saturating_sub(SPOOL_MAX);
        self.write_spool(&lines[keep..])
            .with_context(|| format!("the telemetry spool {}", self.spool.display()))
    }

    /// Append `e` to the mirror; its line.
    fn mirrored(&self, e: &Envelope) -> anyhow::Result<String> {
        use std::io::Write;
        let line = serde_json::to_string(e)? + "\n";
        if std::fs::metadata(&self.mirror).is_ok_and(|m| m.len() > MIRROR_MAX_BYTES) {
            std::fs::rename(&self.mirror, self.mirror.with_extension("jsonl.1"))?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.mirror)
            .and_then(|mut f| f.write_all(line.as_bytes()))
            .with_context(|| format!("the telemetry mirror {}", self.mirror.display()))?;
        Ok(line)
    }

    /// Send `batch` now, without spooling it: into the mirror, then to the control plane, at most
    /// [`BATCH_MAX`] a request. `Ok` once every payload was taken or refused as malformed (and dropped);
    /// an error leaves the caller to send them again. What `usage` sends: its own book keeps each hour
    /// until it is acknowledged, and only the latest counters of an hour are worth sending.
    pub async fn deliver(&self, batch: &[Envelope]) -> anyhow::Result<usize> {
        if batch.is_empty() {
            return Ok(0);
        }
        for e in batch {
            self.mirrored(e)?;
        }
        let cred = crate::deployment::Credential::load(&self.credential)?;
        let mut took = 0;
        for chunk in batch.chunks(BATCH_MAX) {
            took += self.send(&cred, chunk).await?;
        }
        Ok(took)
    }

    /// The limits the control plane answered with since this was last asked, if any.
    pub fn take_limits(&self) -> Option<Limits> {
        self.answered.lock().unwrap().take()
    }

    /// The last limits the control plane answered with, as kept beside the spool (none before any).
    pub fn saved_limits(&self) -> Option<Limits> {
        let text = std::fs::read_to_string(&self.limits).ok()?;
        serde_json::from_str(&text)
            .inspect_err(|e| eprintln!("telemetry: {} doesn't read ({e})", self.limits.display()))
            .ok()
    }

    /// The control plane answered 200 with `body`: keep its limits, if it says any.
    fn answered(&self, body: &serde_json::Value) {
        let Some(l) = Limits::in_answer(body) else {
            return;
        };
        let tmp = self.limits.with_extension("json.tmp");
        if let Err(e) = serde_json::to_vec(&l)
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(std::fs::write(&tmp, b)?))
            .and_then(|_| Ok(std::fs::rename(&tmp, &self.limits)?))
        {
            eprintln!(
                "telemetry: limits not kept in {} ({e:#}); held until restart",
                self.limits.display()
            );
        }
        *self.answered.lock().unwrap() = Some(l);
    }

    fn spooled(&self) -> anyhow::Result<Vec<String>> {
        match std::fs::read_to_string(&self.spool) {
            Ok(t) => Ok(t
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(String::from)
                .collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    fn write_spool(&self, lines: &[String]) -> anyhow::Result<()> {
        let tmp = self.spool.with_extension("jsonl.tmp");
        let mut text = lines.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.spool)?;
        Ok(())
    }

    /// Payloads waiting to be sent.
    pub fn pending(&self) -> anyhow::Result<usize> {
        Ok(self.spooled()?.len())
    }

    /// Drop every payload waiting to be sent; how many there were. The mirror keeps its copy of each.
    pub fn clear(&self) -> anyhow::Result<usize> {
        let n = self.spooled()?.len();
        if n > 0 {
            self.write_spool(&[])?;
        }
        Ok(n)
    }

    /// Send `batch`; the number the control plane took. A batch refused as malformed (400) is sent again
    /// one by one, so only the payloads it refuses are dropped; any other answer is an error, and
    /// nothing is dropped.
    async fn send(
        &self,
        cred: &crate::deployment::Credential,
        batch: &[Envelope],
    ) -> anyhow::Result<usize> {
        let post = |b: &[Envelope]| {
            let v = serde_json::to_value(b);
            async move { cred.call("POST", "/v1/telemetry", &v?).await }
        };
        let (status, body) = post(batch).await?;
        match status {
            200 => {
                self.answered(&body);
                return Ok(batch.len());
            }
            400 if batch.len() > 1 => {}
            400 => {
                eprintln!(
                    "telemetry: the control plane refused a payload ({}); dropped",
                    body["error"]
                );
                return Ok(0);
            }
            _ => anyhow::bail!("control plane answered {status}: {}", body["error"]),
        }
        let mut took = 0;
        for e in batch {
            let (status, body) = post(std::slice::from_ref(e)).await?;
            match status {
                200 => {
                    self.answered(&body);
                    took += 1;
                }
                400 => eprintln!(
                    "telemetry: the control plane refused a payload ({}); dropped",
                    body["error"]
                ),
                _ => anyhow::bail!("control plane answered {status}: {}", body["error"]),
            }
        }
        Ok(took)
    }

    /// Send the spool, oldest first, in batches; the number sent. Anything but a payload the control
    /// plane refuses as malformed stops the round and stays spooled.
    pub async fn flush(&self) -> anyhow::Result<usize> {
        let cred = crate::deployment::Credential::load(&self.credential)?;
        let mut sent = 0;
        loop {
            let lines = self.spooled()?;
            if lines.is_empty() {
                return Ok(sent);
            }
            let n = lines.len().min(BATCH_MAX);
            // Only what holds to the contract leaves, whatever the spool file was made to hold.
            let batch: Vec<Envelope> = lines[..n]
                .iter()
                .filter_map(|l| match serde_json::from_str(l) {
                    Ok(e) => Some(e),
                    Err(err) => {
                        eprintln!("telemetry: a spooled line outside the contract, dropped: {err}");
                        None
                    }
                })
                .collect();
            if !batch.is_empty() {
                sent += self.send(&cred, &batch).await?;
            }
            // Re-read: a payload recorded while this batch was in flight stays.
            let now = self.spooled()?;
            let done = now.iter().take_while(|l| lines[..n].contains(l)).count();
            self.write_spool(&now[done..])?;
        }
    }
}

#[cfg(test)]
mod outbox_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn heartbeat() -> Envelope {
        serde_json::from_str(r#"{"contract":1,"deployment":"dep-test","sent_at":"2026-10-17T04:05:26Z","payload":{"channel":"state","body":{"engine_version":"0.1.0","directory_event_version":1,"platform":"gcp","uptime_seconds":0,"health":"ok","conditions":[],"index_lag_seconds":0,"index_failures":0}}}"#)
            .expect("a contract-1 state payload")
    }

    /// A directory nobody may write to, as a Kubernetes secret mount is; `None` where the test runs as
    /// root, which writes anyway.
    fn read_only_dir() -> Option<tempfile::TempDir> {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("deployment.json"), "{}").unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = d.path().join(".probe");
        if std::fs::write(&probe, "").is_ok() {
            let _ = std::fs::remove_file(probe);
            return None;
        }
        Some(d)
    }

    #[test]
    fn without_a_mirror_setting_the_mirror_and_spool_sit_beside_the_credential() {
        let o = Outbox::at("/etc/memstore/deployment.json".into(), None);
        assert_eq!(
            o.mirror(),
            std::path::Path::new("/etc/memstore/telemetry.jsonl")
        );
        assert_eq!(
            o.spool(),
            std::path::Path::new("/etc/memstore/telemetry.spool.jsonl")
        );
    }

    #[test]
    fn the_spool_follows_the_mirror() {
        let o = Outbox::at(
            "/etc/memstore/deployment.json".into(),
            Some("/tmp/x/telemetry.jsonl".into()),
        );
        assert_eq!(
            o.spool(),
            std::path::Path::new("/tmp/x/telemetry.spool.jsonl")
        );
    }

    /// The staging failure: the credential on a read-only mount and the mirror moved to a writable
    /// directory. The spool stayed beside the credential, so every payload was refused and nothing
    /// was ever sent ("telemetry: not recorded: Read-only file system").
    #[test]
    fn a_read_only_credential_with_a_writable_mirror_records_and_queues_payloads() {
        let Some(ro) = read_only_dir() else { return };
        let rw = tempfile::tempdir().unwrap();
        let o = Outbox::at(
            ro.path().join("deployment.json"),
            Some(rw.path().join("telemetry.jsonl")),
        );
        o.record(&heartbeat())
            .expect("recorded beside the writable mirror");
        o.record(&heartbeat()).unwrap();
        assert_eq!(o.pending().unwrap(), 2);
        assert_eq!(
            std::fs::read_to_string(o.mirror()).unwrap().lines().count(),
            2
        );
        assert!(
            std::fs::read_dir(ro.path()).unwrap().count() == 1,
            "nothing written beside the credential"
        );
    }

    #[test]
    fn a_payload_that_cannot_be_recorded_names_the_file() {
        let Some(ro) = read_only_dir() else { return };
        let o = Outbox::at(ro.path().join("deployment.json"), None);
        let err = format!("{:#}", o.record(&heartbeat()).unwrap_err());
        assert!(
            err.contains("telemetry mirror") && err.contains("telemetry.jsonl"),
            "{err}"
        );
    }
}

#[cfg(test)]
mod inventory_tests {
    use super::*;

    #[test]
    fn every_known_source_prefix_names_its_connector() {
        let cases = [
            ("slack:C042/1724100000.12", Connector::Slack),
            ("github:acme/api#12", Connector::Github),
            ("ampup:meeting:42", Connector::Ampup),
            ("ampup:call:42", Connector::Ampup),
            ("gong:123", Connector::Gong),
            ("zoom:abc", Connector::Zoom),
            ("recall:bot-1", Connector::Recall),
            ("meeting:2026-10-01", Connector::Meeting),
            ("hubspot:deal:42", Connector::Hubspot),
            ("salesforce:opp:42", Connector::Salesforce),
            ("dynamicsCRM:opp:42", Connector::DynamicsCrm),
            ("crm:deal:42", Connector::Crm),
            ("gmail:msg-1", Connector::Gmail),
            ("outlook:msg-1", Connector::Outlook),
            ("email:msg-1", Connector::Email),
            ("granola:note-1", Connector::Granola),
            ("doc:handbook", Connector::Doc),
            ("note:1", Connector::Note),
            ("mcp:remember_memory:amy:1", Connector::AgentMemory),
            ("goal:renewals", Connector::Engine),
            ("compile:renewals:1", Connector::Engine),
        ];
        for (source, want) in cases {
            assert_eq!(Connector::of(source), want, "{source}");
        }
    }

    #[test]
    fn an_unknown_or_miscased_source_is_other() {
        for source in [
            "",
            "jira:ABC-1",
            "mcp:other_tool:1",
            "Slack:C042",
            "dynamicscrm:opp:42",
            "GMAIL:x",
            "slack",
        ] {
            assert_eq!(Connector::of(source), Connector::Other, "{source:?}");
        }
    }

    #[test]
    fn a_source_is_of_the_type_that_claims_it() {
        let cases = [
            ("meeting:1", EpisodeKind::SalesCall),
            ("gong:1", EpisodeKind::SalesCall),
            ("ampup:meeting:1", EpisodeKind::SalesCall),
            ("slack:C042/1", EpisodeKind::SlackThread),
            ("gmail:1", EpisodeKind::Email),
            ("hubspot:deal:1", EpisodeKind::CrmUpdate),
            ("dynamicsCRM:opp:1", EpisodeKind::CrmUpdate),
            ("note:1", EpisodeKind::Doc),
            ("mcp:remember_memory:amy:1", EpisodeKind::Doc),
            ("goal:renewals", EpisodeKind::Engine),
            ("compile:renewals:1", EpisodeKind::Engine),
            ("ampup:call:1", EpisodeKind::Untyped),
            ("jira:ABC-1", EpisodeKind::Untyped),
            ("Slack:C042/1", EpisodeKind::Untyped),
        ];
        for (source, want) in cases {
            assert_eq!(EpisodeKind::of(source), want, "{source}");
        }
    }

    /// A type added to `episode_types` without a key here would count its episodes as `untyped`.
    #[test]
    fn every_episode_type_has_its_own_key() {
        for t in crate::episode_types::all() {
            for p in t.source_prefixes() {
                assert_ne!(
                    EpisodeKind::of(&format!("{p}x")),
                    EpisodeKind::Untyped,
                    "{} ({p})",
                    t.name()
                );
            }
        }
    }

    fn line(body: serde_json::Value) -> String {
        serde_json::json!({"contract": 2, "deployment": "dep-test", "sent_at": "2026-10-17T04:05:26Z",
                           "payload": {"channel": "inventory", "body": body}})
        .to_string()
    }

    fn body() -> serde_json::Value {
        serde_json::json!({
            "scopes": {"orgs": 2, "teams": 1, "users": 0},
            "episodes": 3, "facts": 7,
            "episodes_by_type": {"slack_thread": 2, "doc": 1},
            "episodes_by_connector": {"slack": 2, "note": 1},
            "schemas": {"builtin": {"sales": 1}, "custom": 1, "none": 1, "types": 9, "predicates": 40, "metrics": 2}
        })
    }

    #[test]
    fn an_inventory_holds_to_the_contract_and_reads_back_as_written() {
        assert_eq!(check(&line(body())).unwrap(), 1);
        let e: Envelope = serde_json::from_str(&line(body())).unwrap();
        let Payload::Inventory(inv) = &e.payload else {
            panic!("{:?}", e.payload)
        };
        assert_eq!(inv.episodes_by_connector[&Connector::Slack], 2);
        assert_eq!(
            serde_json::to_value(&e.payload).unwrap()["body"],
            body(),
            "written back unchanged"
        );
    }

    #[test]
    fn an_inventory_with_a_key_or_field_outside_the_contract_is_refused() {
        let tampered = [
            ("/episodes_by_connector", "acme-slack", "unknown variant"),
            ("/episodes_by_type", "custom_type", "unknown variant"),
            ("/schemas/builtin", "acme_schema", "unknown variant"),
            ("", "org", "unknown field"),
            ("/scopes", "names", "unknown field"),
            ("/schemas", "names", "unknown field"),
        ];
        for (at, key, why) in tampered {
            let mut b = body();
            b.pointer_mut(at).unwrap()[key] = serde_json::json!(1);
            let err = check(&line(b)).unwrap_err().to_string();
            assert!(err.contains(why) && err.contains(key), "{at}/{key}: {err}");
        }
        let mut b = body();
        b["episodes"] = serde_json::json!(-1);
        assert!(check(&line(b)).is_err(), "a count is never negative");
        let mut b = body();
        b["episodes_by_connector"]["slack"] = serde_json::json!("C042");
        assert!(check(&line(b)).is_err(), "a count is a number");
    }

    #[test]
    fn the_schema_closes_every_key() {
        let s = schema().to_string();
        for key in [
            "dynamics_crm",
            "agent_memory",
            "slack_thread",
            "engineering",
            "alerts",
            "http_5xx_rate",
            "store_commit_failures",
        ] {
            assert!(s.contains(&format!("\"{key}\"")), "{key} in {s}");
        }
        let v = schema();
        let inv = &v["$defs"]["Inventory"];
        assert_eq!(inv["additionalProperties"], false, "{inv}");
        for map in ["episodes_by_type", "episodes_by_connector"] {
            assert_eq!(
                inv["properties"][map]["additionalProperties"], false,
                "{map}: {inv}"
            );
        }
        assert_eq!(
            v["$defs"]["Schemas"]["properties"]["builtin"]["additionalProperties"],
            false
        );
        for def in ["Alerts", "AlertEvent"] {
            assert_eq!(v["$defs"][def]["additionalProperties"], false, "{def}");
        }
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    fn line(body: serde_json::Value) -> String {
        serde_json::json!({"contract": 4, "deployment": "dep-test", "sent_at": "2026-10-18T10:20:00Z",
                           "payload": {"channel": "usage", "body": body}})
        .to_string()
    }

    fn body() -> serde_json::Value {
        serde_json::json!({
            "hour": "2026-10-18T10:00:00Z",
            "counters": {"searches": 3, "asks": 1, "asks_byok": 0, "ingested_episodes": 2,
                         "ingested_units": 3, "turns": 0, "reads": 1, "facts_stored": 40,
                         "storage_bytes": 9000, "active_seats": 1,
                         "extraction_tokens": {"claude": 700}}
        })
    }

    #[test]
    fn a_usage_payload_holds_to_the_contract_and_reads_back_as_written() {
        assert_eq!(check(&line(body())).unwrap(), 1);
        let e: Envelope = serde_json::from_str(&line(body())).unwrap();
        assert_eq!(serde_json::to_value(&e.payload).unwrap()["body"], body());
        assert_eq!(CONTRACT, 5);
    }

    #[test]
    fn an_hour_off_its_start_or_a_field_outside_the_contract_is_refused() {
        for hour in [
            "2026-10-18T10:30:00Z",
            "2026-10-18T10:00:01Z",
            "2026-10-18T10:00:00.5Z",
        ] {
            let mut b = body();
            b["hour"] = serde_json::json!(hour);
            let err = check(&line(b)).unwrap_err().to_string();
            assert!(err.contains("an hour by its start"), "{hour}: {err}");
        }
        let tampered = [
            ("", "org", "unknown field"),
            ("/counters", "queries", "unknown field"),
            (
                "/counters/extraction_tokens",
                "acme-model",
                "unknown variant",
            ),
        ];
        for (at, key, why) in tampered {
            let mut b = body();
            b.pointer_mut(at).unwrap()[key] = serde_json::json!(1);
            let err = check(&line(b)).unwrap_err().to_string();
            assert!(err.contains(why) && err.contains(key), "{at}/{key}: {err}");
        }
        let mut b = body();
        b["counters"]["searches"] = serde_json::json!(-1);
        assert!(check(&line(b)).is_err(), "a count is never negative");
        let mut b = body();
        b["counters"].as_object_mut().unwrap().remove("turns");
        assert!(check(&line(b)).is_err(), "every counter is there");
    }

    #[test]
    fn a_model_is_counted_under_its_family() {
        let cases = [
            ("anthropic/claude-haiku-5.5", ModelFamily::Claude),
            ("claude-sonnet-4-5", ModelFamily::Claude),
            (
                "us.anthropic.claude-3-5-haiku-20241022-v1:0",
                ModelFamily::Claude,
            ),
            ("gpt-5-mini", ModelFamily::Gpt),
            ("openai/gpt-oss-120b", ModelFamily::Gpt),
            ("o3-mini", ModelFamily::Gpt),
            ("openai/o4-mini", ModelFamily::Gpt),
            ("google/gemini-2.5-flash", ModelFamily::Gemini),
            ("gemini-2.5-pro", ModelFamily::Gemini),
            ("meta-llama/llama-4-maverick", ModelFamily::Llama),
            ("snowflake-llama-3.3-70b", ModelFamily::Llama),
            ("mistralai/mixtral-8x22b-instruct", ModelFamily::Mistral),
            ("mistral-large2", ModelFamily::Mistral),
            ("qwen/qwen3-235b", ModelFamily::Other),
            ("deepseek/deepseek-r1", ModelFamily::Other),
            ("", ModelFamily::Other),
        ];
        for (model, want) in cases {
            assert_eq!(ModelFamily::of(model), want, "{model}");
        }
    }

    #[test]
    fn limits_are_read_from_an_answer_or_left_alone() {
        let l = Limits::in_answer(&serde_json::json!({"accepted": 1,
            "limits": {"ingest": "stopped", "ask": "ok", "reason": "Starter credits are used up"}}))
        .unwrap();
        assert_eq!((l.ingest, l.ask), (Gate::Stopped, Gate::Ok));
        assert!(
            l.refusal("Ingestion")
                .ends_with("Starter credits are used up")
        );
        assert_eq!(Limits::in_answer(&serde_json::json!({"accepted": 1})), None);
        assert_eq!(
            Limits::in_answer(&serde_json::json!({"limits": {"ingest": "maybe", "ask": "ok"}})),
            None,
            "limits that don't read change nothing"
        );
        let long = Limits::in_answer(
            &serde_json::json!({"limits": {"ingest": "stopped", "ask": "ok",
            "reason": format!("a\nb{}", "x".repeat(1000))}}),
        )
        .unwrap();
        let r = long.reason.unwrap();
        assert!(r.len() == Limits::MAX_REASON && !r.contains('\n'), "{r}");
    }
}
