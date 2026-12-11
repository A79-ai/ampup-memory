//! Requests to AWS APIs (Bedrock, ECR) signed with SigV4 by the credentials AWS's default chain finds: an EKS Pod
//! Identity association (`AWS_CONTAINER_CREDENTIALS_FULL_URI`), IRSA's web identity, an instance profile, or keys in
//! the environment. No key is configured for memstore itself; a pod gets its role's credentials, and they are taken
//! again before they run out.

use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use aws_credential_types::Credentials;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
use aws_sigv4::sign::v4;

/// The default chain, built once (it reads the environment and the profile files when built).
static CHAIN: tokio::sync::OnceCell<SharedCredentialsProvider> = tokio::sync::OnceCell::const_new();

/// The credentials last taken, kept until five minutes before they run out.
static HELD: std::sync::Mutex<Option<Credentials>> = std::sync::Mutex::new(None);

/// How long before they run out credentials are taken again.
const BEFORE_EXPIRY: Duration = Duration::from_secs(5 * 60);

/// The credentials AWS's default chain finds now.
pub async fn credentials() -> Result<Credentials> {
    if let Some(c) = HELD.lock().unwrap().as_ref()
        && c.expiry()
            .is_none_or(|at| at > SystemTime::now() + BEFORE_EXPIRY)
    {
        return Ok(c.clone());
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
    let c = chain
        .provide_credentials()
        .await
        .context("no AWS credentials: no Pod Identity association, web identity, instance role or keys found")?;
    *HELD.lock().unwrap() = Some(c.clone());
    Ok(c)
}

/// The region an AWS client in this process calls: `AWS_REGION`, else `AWS_DEFAULT_REGION`.
pub fn region() -> Option<String> {
    ["AWS_REGION", "AWS_DEFAULT_REGION"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
}

/// `AWS_ENDPOINT_URL_<SERVICE>`, else `AWS_ENDPOINT_URL`: where a stand-in for AWS (moto, LocalStack) answers in place
/// of `<service>`'s own endpoint, as the AWS SDKs read them.
pub fn endpoint_override(service_env: &str) -> Option<String> {
    [
        format!("AWS_ENDPOINT_URL_{service_env}"),
        "AWS_ENDPOINT_URL".into(),
    ]
    .iter()
    .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
    .map(|v| v.trim_end_matches('/').to_string())
}

/// Signs `req` for `service` (its signing name: `bedrock`, `ecr`) in `region`, adding the `Authorization`,
/// `X-Amz-Date` and (with temporary credentials) `X-Amz-Security-Token` headers. Its body must be in memory.
pub async fn sign_request(req: &mut reqwest::Request, service: &str, region: &str) -> Result<()> {
    let identity = credentials().await?.into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name(service)
        .time(SystemTime::now())
        .settings(SigningSettings::default())
        .build()
        .context("SigV4 signing parameters")?
        .into();
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect();
    let body = req.body().and_then(|b| b.as_bytes()).unwrap_or_default();
    let signable = SignableRequest::new(
        req.method().as_str(),
        req.url().as_str(),
        headers.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        SignableBody::Bytes(body),
    )
    .context("a request SigV4 can sign")?;
    let (instructions, _) = sign(signable, &params)
        .context("SigV4 signing")?
        .into_parts();
    for (name, value) in instructions.headers() {
        req.headers_mut().insert(
            reqwest::header::HeaderName::from_bytes(name.as_bytes())?,
            reqwest::header::HeaderValue::from_str(value)?,
        );
    }
    Ok(())
}
