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
}

/// Most payloads the spool keeps (the oldest go first): a day of heartbeats a minute apart.
pub const SPOOL_MAX: usize = 1440;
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
        let mut lines = self.spooled()?;
        lines.push(line.trim_end().to_string());
        let keep = lines.len().saturating_sub(SPOOL_MAX);
        self.write_spool(&lines[keep..])
            .with_context(|| format!("the telemetry spool {}", self.spool.display()))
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
            200 => return Ok(batch.len()),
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
                200 => took += 1,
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
            let n = lines.len().min(100);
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
