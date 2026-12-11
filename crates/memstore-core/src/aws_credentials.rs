//! The process's AWS credentials, from the chain AWS's SDKs use: an EKS Pod Identity association
//! (`AWS_CONTAINER_CREDENTIALS_FULL_URI`), IRSA's web identity, an instance profile, or keys in the environment. No
//! key is configured for memstore itself.
//!
//! One copy is held for the whole process and taken again shortly before it runs out, so S3 (every Iceberg file
//! read and write) and the requests memstore signs itself (Bedrock, ECR) share one fetch. Without it, each S3 file
//! IO fetched again: iceberg-storage-opendal builds a fresh OpenDAL operator, and so a fresh reqsign cache, for
//! every file it opens, and a single read asked the credentials endpoint hundreds of times. Glue keeps its own
//! SDK client, whose cache fetches once per catalog.
//!
//! A refusal or a failure is never held: it is the caller's error, and the next caller asks again. Credentials that
//! have already run out are handed on as they are, and the signer refuses them with its own error.

use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use aws_credential_types::Credentials;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};

/// The default chain, built once (it reads the environment and the profile files when built).
static CHAIN: tokio::sync::OnceCell<SharedCredentialsProvider> = tokio::sync::OnceCell::const_new();

/// The credentials last taken, and when to take them again.
static HELD: std::sync::Mutex<Option<(Credentials, Option<SystemTime>)>> =
    std::sync::Mutex::new(None);

/// One fetch at a time: callers that find the held credentials due wait for the one fetching.
static FETCHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How long before they run out credentials are taken again (or half their life, when they come with less).
const BEFORE_EXPIRY: Duration = Duration::from_secs(5 * 60);

fn held() -> Option<Credentials> {
    let held = HELD.lock().unwrap();
    let (c, due) = held.as_ref()?;
    due.is_none_or(|at| SystemTime::now() < at)
        .then(|| c.clone())
}

/// The credentials AWS's default chain finds now: the held ones until they are due, then fetched again.
pub async fn credentials() -> Result<Credentials> {
    if let Some(c) = held() {
        return Ok(c);
    }
    let _turn = FETCHING.lock().await;
    // Another caller may have fetched while this one waited.
    if let Some(c) = held() {
        return Ok(c);
    }
    let chain = CHAIN
        .get_or_init(|| async {
            let chain =
                aws_config::default_provider::credentials::DefaultCredentialsChain::builder()
                    .build()
                    .await;
            SharedCredentialsProvider::new(chain)
        })
        .await;
    let c = chain.provide_credentials().await.context(
        "no AWS credentials: no Pod Identity association, web identity, instance role or keys found",
    )?;
    let now = SystemTime::now();
    let due = c.expiry().map(|at| {
        let life = at.duration_since(now).unwrap_or_default();
        at - BEFORE_EXPIRY.min(life / 2)
    });
    *HELD.lock().unwrap() = Some((c.clone(), due));
    Ok(c)
}

/// The held credentials for OpenDAL's S3 requests (reqsign's signer), which every S3 operator in the process
/// shares through `OpenDalResolvingStorageFactory::with_s3_credential_loader`.
#[derive(Debug, Default)]
pub struct S3Credentials;

impl reqsign_core::ProvideCredential for S3Credentials {
    type Credential = reqsign_aws_v4::Credential;

    async fn provide_credential(
        &self,
        _: &reqsign_core::Context,
    ) -> reqsign_core::Result<Option<Self::Credential>> {
        // reqsign's chain logs a provider's error and moves on, so the cause is said here too.
        let c = credentials().await.map_err(|e| {
            eprintln!("memstore: no AWS credentials for S3: {e:#}");
            reqsign_core::Error::credential_invalid(format!("{e:#}"))
        })?;
        let expires_in = match c.expiry() {
            Some(at) => {
                let secs = match at.duration_since(SystemTime::UNIX_EPOCH) {
                    Ok(d) => d.as_secs() as i64,
                    Err(e) => -(e.duration().as_secs() as i64),
                };
                Some(reqsign_core::time::Timestamp::from_second(secs)?)
            }
            None => None,
        };
        Ok(Some(reqsign_aws_v4::Credential {
            access_key_id: c.access_key_id().to_string(),
            secret_access_key: c.secret_access_key().to_string(),
            session_token: c.session_token().map(str::to_string),
            expires_in,
        }))
    }
}
