//! Platform adapters (spec seams A-1..A-3). Every platform speaks the Iceberg REST catalog
//! protocol, so an adapter is only the catalog address, auth and storage props.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use iceberg::memory::{MEMORY_CATALOG_WAREHOUSE, MemoryCatalogBuilder};
use iceberg::{Catalog, CatalogBuilder};
use iceberg_catalog_rest::RestCatalogBuilder;
use iceberg_storage_opendal::{OpenDalResolvingStorageFactory, OpenDalStorageFactory};

/// Build the catalog named by `MEMSTORE_PLATFORM` (gcp | snowflake | rest | local).
const SPCS_TOKEN: &str = "/snowflake/session/token";

/// `SNOWFLAKE_PAT`, or the file `SNOWFLAKE_PAT_FILE` names (SPCS mounts secret references as files).
fn snowflake_pat() -> Option<String> {
    let pat = match std::env::var("SNOWFLAKE_PAT_FILE") {
        Ok(path) => std::fs::read_to_string(path).ok()?,
        Err(_) => std::env::var("SNOWFLAKE_PAT").ok()?,
    };
    Some(pat.trim().to_string()).filter(|p| !p.is_empty())
}

pub async fn catalog_from_env() -> Result<Arc<dyn Catalog>> {
    let platform = env("MEMSTORE_PLATFORM")?;
    if platform == "local" {
        return local(&env("MEMSTORE_WAREHOUSE")?).await;
    }
    let props = match platform.as_str() {
        "gcp" => gcp_props(&env("GCP_PROJECT")?, &env("GCS_BUCKET")?)?,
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
        "rest" => {
            let mut props = HashMap::from([
                ("uri".into(), env("MEMSTORE_REST_URI")?),
                ("warehouse".into(), env("MEMSTORE_WAREHOUSE")?),
            ]);
            // Extra catalog/storage props as `key=value;key=value` (e.g. credential, s3.endpoint).
            for kv in std::env::var("MEMSTORE_REST_PROPS")
                .unwrap_or_default()
                .split(';')
            {
                if let Some((k, v)) = kv.split_once('=') {
                    props.insert(k.trim().into(), v.trim().into());
                }
            }
            props
        }
        other => bail!("unknown MEMSTORE_PLATFORM {other}"),
    };
    let catalog = RestCatalogBuilder::default()
        .with_storage_factory(Arc::new(OpenDalResolvingStorageFactory::new()))
        .load(platform, props)
        .await?;
    Ok(Arc::new(catalog))
}

/// GCP: BigLake metastore Iceberg REST catalog over a Cloud Storage bucket (end-user credentials).
pub fn gcp_props(project: &str, bucket: &str) -> Result<HashMap<String, String>> {
    let token = gcp_token()?;
    Ok(HashMap::from([
        (
            "uri".into(),
            "https://biglake.googleapis.com/iceberg/v1/restcatalog".into(),
        ),
        ("warehouse".into(), format!("gs://{bucket}")),
        ("token".into(), token.clone()),
        ("header.x-goog-user-project".into(), project.into()),
        (iceberg::io::GCS_TOKEN.into(), token),
    ]))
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

/// Local filesystem catalog for tests and development.
pub async fn local(warehouse: &str) -> Result<Arc<dyn Catalog>> {
    let catalog = MemoryCatalogBuilder::default()
        .with_storage_factory(Arc::new(OpenDalStorageFactory::Fs))
        .load(
            "local",
            HashMap::from([(MEMORY_CATALOG_WAREHOUSE.into(), warehouse.into())]),
        )
        .await?;
    Ok(Arc::new(catalog))
}

// ponytail: shells out to gcloud and never refreshes (1h token). Swap for workload identity
// via the metadata server when the engine runs on GKE/Cloud Run.
fn gcp_token() -> Result<String> {
    if let Ok(t) = std::env::var("GCP_ACCESS_TOKEN") {
        return Ok(t);
    }
    // Cloud Run services and jobs (no gcloud): the service account's token from the metadata server.
    if ["K_SERVICE", "CLOUD_RUN_JOB"]
        .iter()
        .any(|k| std::env::var(k).is_ok())
    {
        return metadata_token();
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
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

fn metadata_token() -> Result<String> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect("metadata.google.internal:80")?;
    s.write_all(
        b"GET /computeMetadata/v1/instance/service-accounts/default/token HTTP/1.0\r\n\
          Host: metadata.google.internal\r\nMetadata-Flavor: Google\r\n\r\n",
    )?;
    let mut resp = String::new();
    s.read_to_string(&mut resp)?;
    let body = resp.split("\r\n\r\n").nth(1).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(body).context("metadata token response")?;
    v["access_token"]
        .as_str()
        .map(String::from)
        .context("no access_token from the metadata server")
}

fn env(k: &str) -> Result<String> {
    std::env::var(k).with_context(|| format!("{k} is not set"))
}
