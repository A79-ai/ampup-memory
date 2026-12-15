//! Client ID Metadata Documents: a client whose `client_id` is an https URL is described by the JSON document at
//! that URL. The document is fetched only while a pairing window is open (at `/authorize`), from a public address
//! alone, resolved once and connected to as resolved (no second lookup to rebind), with no redirects followed, a
//! 5 KB cap and a 5-second budget. A valid document is cached as its `Cache-Control` says (60 s to a day); a failed
//! fetch or an invalid document never is.
//!
//! Test only: `AMPUP_MEMORY_PERSONAL_TEST_CIMD_ROOT=<PEM file>` trusts that root instead of the system's and lets
//! loopback addresses through, so a test can serve a document on this machine. Nothing else turns the guards off.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Limited};
use serde_json::Value;

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

use super::check::{self, Url};

const MAX_BYTES: usize = 5 * 1024;
const BUDGET: Duration = Duration::from_secs(5);
pub const TEST_ROOT_VAR: &str = "AMPUP_MEMORY_PERSONAL_TEST_CIMD_ROOT";

/// What a valid document says about its client.
#[derive(Debug, Clone)]
pub struct ClientDoc {
    pub client_name: String,
    pub redirect_uris: Vec<String>,
}

#[derive(Default)]
pub struct Cache(Mutex<HashMap<String, (ClientDoc, Instant)>>);

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cache")
    }
}

/// The client described at `client_id` (an https URL), from the cache or fetched now.
pub async fn client(cache: &Arc<Cache>, client_id: &str) -> Result<ClientDoc> {
    if let Some((doc, until)) = cache.0.lock().unwrap().get(client_id)
        && *until > Instant::now()
    {
        return Ok(doc.clone());
    }
    let url = check::cimd_url(client_id).map_err(|why| anyhow!("the client_id {why}"))?;
    let (body, max_age) = tokio::time::timeout(BUDGET, fetch(&url))
        .await
        .map_err(|_| anyhow!("the client's metadata document didn't arrive within 5 seconds"))??;
    let doc = parse(client_id, &body)?;
    if let Some(age) = max_age {
        let mut c = cache.0.lock().unwrap();
        c.retain(|_, (_, until)| *until > Instant::now());
        if c.len() < 256 {
            c.insert(client_id.to_string(), (doc.clone(), Instant::now() + age));
        }
    }
    Ok(doc)
}

/// The document's JSON, checked: an object whose `client_id` is the URL it came from exactly, with a `client_name`
/// and `redirect_uris` (each https or loopback), and no shared secret (it is a public client: `none`).
pub fn parse(client_id: &str, body: &[u8]) -> Result<ClientDoc> {
    let v: Value =
        serde_json::from_slice(body).context("the client's metadata document isn't JSON")?;
    let o = v
        .as_object()
        .ok_or_else(|| anyhow!("the client's metadata document isn't a JSON object"))?;
    if o.get("client_id").and_then(Value::as_str) != Some(client_id) {
        bail!("the client's metadata document names another client_id than its URL");
    }
    if o.contains_key("client_secret") || o.contains_key("client_secret_expires_at") {
        bail!(
            "the client's metadata document holds a client_secret, which a metadata document must not"
        );
    }
    match o.get("token_endpoint_auth_method").and_then(Value::as_str) {
        None | Some("none") => {}
        Some(m) => bail!(
            "the client's metadata document asks for token_endpoint_auth_method {m}; this server takes public \
             clients (none) by metadata document"
        ),
    }
    let name = o
        .get("client_name")
        .and_then(Value::as_str)
        .map(|n| check::display_text(n, 100))
        .filter(|n| !n.is_empty())
        .ok_or_else(|| anyhow!("the client's metadata document has no client_name"))?;
    let uris: Vec<String> = o
        .get("redirect_uris")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if uris.is_empty() {
        bail!("the client's metadata document has no redirect_uris");
    }
    if let Some(bad) = uris.iter().find(|u| !check::redirect_uri_ok(u)) {
        bail!(
            "the client's metadata document has a redirect URI that is neither https nor loopback: {bad}"
        );
    }
    Ok(ClientDoc {
        client_name: name,
        redirect_uris: uris,
    })
}

/// How long a response may be cached: its `max-age` within a minute and a day, five minutes by default, and not at
/// all for `no-store` or `no-cache`.
fn max_age(cc: Option<&str>) -> Option<Duration> {
    let Some(cc) = cc else {
        return Some(Duration::from_secs(300));
    };
    let mut age = 300;
    for d in cc.split(',').map(|d| d.trim().to_ascii_lowercase()) {
        if d == "no-store" || d == "no-cache" {
            return None;
        }
        if let Some(n) = d
            .strip_prefix("max-age=")
            .and_then(|n| n.parse::<u64>().ok())
        {
            age = n;
        }
    }
    Some(Duration::from_secs(age.clamp(60, 86400)))
}

/// The addresses `url`'s host resolves to that may be fetched.
async fn addresses(url: &Url, test: bool) -> Result<Vec<SocketAddr>> {
    let port = url.port.unwrap_or(443);
    let all: Vec<SocketAddr> = match url.ip() {
        Some(ip) => vec![SocketAddr::new(ip, port)],
        None => tokio::net::lookup_host((url.host.as_str(), port))
            .await
            .with_context(|| format!("couldn't resolve {}", url.host))?
            .collect(),
    };
    let ok = |ip: IpAddr| check::is_public(ip) || (test && ip.is_loopback());
    let public: Vec<SocketAddr> = all.iter().copied().filter(|a| ok(a.ip())).collect();
    if public.is_empty() {
        bail!(
            "{} resolves to no public address: a client's metadata document is fetched from the internet only",
            url.host
        );
    }
    Ok(public)
}

fn tls_config(test_root: Option<&str>) -> Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    match test_root {
        Some(p) => {
            let pem = std::fs::read(p).with_context(|| format!("{TEST_ROOT_VAR} {p}"))?;
            for c in CertificateDer::pem_slice_iter(&pem) {
                roots.add(c.map_err(|e| anyhow!("{TEST_ROOT_VAR} {p}: {e}"))?)?;
            }
        }
        None => {
            for c in rustls_native_certs::load_native_certs().certs {
                let _ = roots.add(c);
            }
        }
    }
    if roots.is_empty() {
        bail!("no trusted roots to check the client's metadata host with");
    }
    // ring has no post-quantum key exchange (rustls 0.23.49 deprecates its default_provider for that); moving to
    // aws-lc-rs changes every TLS connection the front makes, so it is a change of its own.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let c = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(c))
}

/// `GET url` over TLS to one of its vetted addresses: (body, how long it may be cached).
async fn fetch(url: &Url) -> Result<(Bytes, Option<Duration>)> {
    let test_root = std::env::var(TEST_ROOT_VAR).ok().filter(|v| !v.is_empty());
    let addrs = addresses(url, test_root.is_some()).await?;
    let config = tls_config(test_root.as_deref())?;
    let mut tcp = None;
    for a in &addrs {
        if let Ok(Ok(s)) =
            tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(a)).await
        {
            tcp = Some(s);
            break;
        }
    }
    let tcp = tcp.ok_or_else(|| anyhow!("couldn't connect to {}", url.authority()))?;
    let name = match url.ip() {
        Some(ip) => rustls::pki_types::ServerName::IpAddress(ip.into()),
        None => rustls::pki_types::ServerName::try_from(url.host.clone())
            .map_err(|_| anyhow!("{} isn't a host name", url.host))?,
    };
    let tls = tokio_rustls::TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .with_context(|| format!("TLS with {}", url.authority()))?;
    let (mut sender, conn) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tls)).await?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = http::Request::get(url.path.as_str())
        .header(http::header::HOST, url.authority())
        .header(http::header::ACCEPT, "application/json")
        .header(http::header::USER_AGENT, "ampup-memory-front")
        .body(Empty::<Bytes>::new())?;
    let res = sender.send_request(req).await?;
    if res.status() != http::StatusCode::OK {
        bail!(
            "the client's metadata document answered {} (redirects aren't followed)",
            res.status().as_u16()
        );
    }
    if res
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
        .is_some_and(|n| n > MAX_BYTES)
    {
        bail!("the client's metadata document is over 5 KB");
    }
    let age = max_age(
        res.headers()
            .get(http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
    );
    let body = Limited::new(res.into_body(), MAX_BYTES)
        .collect()
        .await
        .map_err(|_| anyhow!("the client's metadata document is over 5 KB, or broke off"))?
        .to_bytes();
    Ok((body, age))
}
