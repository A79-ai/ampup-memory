//! What a deployment may tell the control plane: the telemetry contract.
//!
//! A deployment runs in the customer's account and holds their memory. Like ClickHouse BYOC's state
//! exporter, billing scraper and AlertManager, it sends three bounded channels out (state, usage,
//! alerts) and nothing else: no fact, episode or passage text, no query, no entity, predicate or schema
//! name, no org, team, scope or user name, no key, no log line. The full Prometheus set (`/metrics`)
//! stays in the account too: its labels carry org names.
//!
//! The contract is these types. Every field is a number, a time, a version, or a value from a closed
//! set the engine owns; none holds caller text, so a payload can't carry what it has no field for. The
//! control plane reads them with `deny_unknown_fields`, so a field outside the contract is refused,
//! not stored. `memstore telemetry schema` prints the JSON schema; `GET /telemetry` (admin key) shows
//! what this server would send now.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The contract's version: raised when a field is added or its meaning changes.
pub const CONTRACT: u32 = 1;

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
