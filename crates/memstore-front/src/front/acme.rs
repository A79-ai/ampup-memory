//! Certificates from an ACME CA (Let's Encrypt): for a domain name, or for a public IP address (Let's Encrypt's
//! IP certificates come only with the `shortlived` profile, about 160 h, so renewal is automatic and early).
//! TLS-ALPN-01 is answered on the front's own TLS port; HTTP-01, the fallback, on a plain HTTP listener. The account,
//! the certificate and the renewal state persist under `<dir>/front/acme/`.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, NewAccount,
    NewOrder, OrderStatus, RetryPolicy,
};
use rcgen::{CertificateParams, CustomExtension, DistinguishedName, KeyPair, SanType};
use serde_json::{Value, json};

use super::listen::{self, Certs};
use super::{AcmeConfig, Challenge};
use crate::files;

const ACCOUNT: &str = "account.json";
const CERT: &str = "cert.pem";
const KEY: &str = "key.pem";
const STATE: &str = "state.json";
/// Connections the plain HTTP listener holds at once.
const HTTP_CONNECTIONS: usize = 64;

/// HTTP-01 answers under way: token → key authorization.
#[derive(Clone, Default, Debug)]
pub struct Http01Tokens(Arc<Mutex<HashMap<String, String>>>);

fn acme_dir(dir: &Path) -> PathBuf {
    dir.join(super::FRONT_DIR).join("acme")
}

pub fn state_path(dir: &Path) -> PathBuf {
    acme_dir(dir).join(STATE)
}

pub fn cert_path(dir: &Path) -> PathBuf {
    acme_dir(dir).join(CERT)
}

/// The plain HTTP listener: HTTP-01 answers, and a redirect to HTTPS for anything else.
pub async fn http_listener(a: &AcmeConfig, tokens: Http01Tokens, https_port: u16) -> Result<()> {
    let addr: SocketAddr = a
        .http_listen()
        .parse()
        .map_err(|_| anyhow!("acme http_listen {}: give ADDR:PORT", a.http_listen()))?;
    let l = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("listen on {addr}"))?;
    eprintln!("acme: HTTP-01 answers (and redirects to HTTPS) on {addr}");
    // Redirects name the certificate's identifier, never a request's Host.
    let host = match a.ip() {
        Some(IpAddr::V6(v6)) => format!("[{v6}]"),
        _ => a.identifier.clone(),
    };
    // Plain HTTP answers only a token or a redirect: a few connections at once are plenty.
    let slots = Arc::new(tokio::sync::Semaphore::new(HTTP_CONNECTIONS));
    tokio::spawn(async move {
        loop {
            let tcp = match l.accept().await {
                Ok((tcp, _)) => tcp,
                Err(_) => {
                    // Out of file descriptors, say: wait rather than spin.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                drop(tcp);
                continue;
            };
            let (tokens, host) = (tokens.clone(), host.clone());
            tokio::spawn(async move {
                let _slot = slot;
                let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                    let r = http01_answer(&tokens, &req, &host, https_port);
                    async move { Ok::<_, std::convert::Infallible>(r) }
                });
                let conn = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(10))
                    .max_buf_size(super::MAX_HEADER_BYTES)
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(tcp), svc);
                let _ = tokio::time::timeout(Duration::from_secs(30), conn).await;
            });
        }
    });
    Ok(())
}

fn http01_answer(
    tokens: &Http01Tokens,
    req: &Request<Incoming>,
    host: &str,
    https_port: u16,
) -> Response<Full<Bytes>> {
    let path = req.uri().path();
    if let Some(token) = path.strip_prefix("/.well-known/acme-challenge/") {
        let found = tokens.0.lock().unwrap().get(token).cloned();
        return match found {
            Some(k) => Response::builder()
                .header("content-type", "application/octet-stream")
                .body(Full::new(Bytes::from(k)))
                .unwrap(),
            None => Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Full::new(Bytes::new()))
                .unwrap(),
        };
    }
    let port = if https_port == 443 {
        String::new()
    } else {
        format!(":{https_port}")
    };
    Response::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header("location", format!("https://{host}{port}{path}"))
        .body(Full::new(Bytes::new()))
        .unwrap_or_else(|_| {
            let mut r = Response::new(Full::new(Bytes::new()));
            *r.status_mut() = StatusCode::BAD_REQUEST;
            r
        })
}

/// What `state.json` says.
fn read_state(dir: &Path) -> Value {
    std::fs::read_to_string(state_path(dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn write_state(dir: &Path, change: impl FnOnce(&mut Value)) {
    let mut v = read_state(dir);
    change(&mut v);
    if let Err(e) = files::write_json(&state_path(dir), &v) {
        eprintln!("acme: couldn't save {}: {e:#}", state_path(dir).display());
    }
}

fn rfc3339(t: SystemTime) -> String {
    humantime::format_rfc3339_seconds(t).to_string()
}

/// The saved certificate, where it is for this identifier and directory and hasn't ended.
fn saved(dir: &Path, a: &AcmeConfig) -> Option<(String, String, listen::CertInfo)> {
    let st = read_state(dir);
    if st["identifier"].as_str() != Some(a.identifier.as_str())
        || st["directory"].as_str() != Some(a.directory())
    {
        return None;
    }
    let pem = std::fs::read_to_string(acme_dir(dir).join(CERT)).ok()?;
    let key = std::fs::read_to_string(acme_dir(dir).join(KEY)).ok()?;
    let info = listen::cert_info(&pem).ok()?;
    let covers = info
        .names
        .iter()
        .any(|n| n.eq_ignore_ascii_case(&a.identifier));
    (covers && info.not_after > SystemTime::now()).then_some((pem, key, info))
}

/// Serves the saved certificate at start, where there is a usable one (no new order on every restart).
pub fn load_saved(dir: &Path, a: &AcmeConfig, certs: &Arc<Certs>) {
    if let Some((pem, key, info)) = saved(dir, a) {
        match listen::certified_key(&pem, &key) {
            Ok(k) => {
                certs.set(k);
                eprintln!(
                    "acme: serving the saved certificate for {} (until {})",
                    a.identifier,
                    rfc3339(info.not_after)
                );
            }
            Err(e) => eprintln!("acme: the saved certificate is unusable: {e:#}"),
        }
    }
}

/// When a certificate renews: once its renew fraction of its lifetime has passed.
pub fn renew_at(a: &AcmeConfig, info: &listen::CertInfo) -> SystemTime {
    let life = info.lifetime();
    info.not_before + life.mul_f64(a.renew_fraction(life))
}

/// Keeps a certificate in service: orders one where there is none, renews it once its time comes, retries a
/// failure with a growing wait (10 minutes, doubling, at most an hour). Never returns.
pub async fn keep(
    dir: PathBuf,
    a: AcmeConfig,
    certs: Arc<Certs>,
    tokens: Http01Tokens,
    http: bool,
) {
    let mut failures: u32 = 0;
    loop {
        let due = match saved(&dir, &a) {
            Some((_, _, info)) if certs.has_current() => renew_at(&a, &info),
            _ => SystemTime::UNIX_EPOCH,
        };
        let now = SystemTime::now();
        if let Ok(wait) = due.duration_since(now) {
            // Woken at least hourly: a laptop that slept past its time renews when it wakes.
            tokio::time::sleep(wait.min(Duration::from_secs(3600))).await;
            continue;
        }
        let renewing = certs.has_current();
        eprintln!(
            "acme: {} a certificate for {} from {}",
            if renewing { "renewing" } else { "ordering" },
            a.identifier,
            a.directory()
        );
        if let Err(e) = super::private_dir(&dir, "acme") {
            eprintln!("acme: {e:#}");
        }
        write_state(&dir, |v| {
            v["last_attempt"] = rfc3339(SystemTime::now()).into()
        });
        match issue(&dir, &a, &certs, &tokens, http).await {
            Ok(info) => {
                failures = 0;
                let next = renew_at(&a, &info);
                eprintln!(
                    "acme: certificate for {} issued (serial {}), valid until {}; renews at {}",
                    a.identifier,
                    info.serial,
                    rfc3339(info.not_after),
                    rfc3339(next)
                );
            }
            Err(e) => {
                failures += 1;
                // 10, 20, 40 min, then hourly: at most three tries in a first hour, under Let's Encrypt's five
                // failed validations per identifier an hour even when both challenges fail each time.
                let wait = Duration::from_secs(600 * 2u64.pow(failures.min(4) - 1))
                    .min(Duration::from_secs(3600));
                eprintln!("acme: failed ({e:#}); trying again in {}s", wait.as_secs());
                let msg = format!("{e:#}");
                write_state(&dir, |v| {
                    v["last_error"] = msg.into();
                    v["last_error_at"] = rfc3339(SystemTime::now()).into();
                });
                tokio::time::sleep(wait).await;
            }
        }
    }
}

/// The account: the saved one for this directory, else a new one (saved, 0600).
async fn account(dir: &Path, a: &AcmeConfig) -> Result<Account> {
    let builder = || -> Result<instant_acme::AccountBuilder> {
        Ok(match &a.directory_root {
            Some(root) => Account::builder_with_root(root)
                .with_context(|| format!("the directory root {}", root.display()))?,
            None => Account::builder().context("the HTTPS client")?,
        })
    };
    let p = acme_dir(dir).join(ACCOUNT);
    if let Ok(text) = std::fs::read_to_string(&p)
        && let Ok(v) = serde_json::from_str::<Value>(&text)
        && v["directory"].as_str() == Some(a.directory())
        && let Ok(creds) = serde_json::from_value::<AccountCredentials>(v["credentials"].clone())
    {
        return builder()?
            .from_credentials(creds)
            .await
            .context("the saved ACME account");
    }
    let contact = a.contact.as_ref().map(|c| {
        if c.starts_with("mailto:") {
            c.clone()
        } else {
            format!("mailto:{c}")
        }
    });
    let contacts: Vec<&str> = contact.iter().map(String::as_str).collect();
    let (acct, creds) = builder()?
        .create(
            &NewAccount {
                contact: &contacts,
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            a.directory().to_string(),
            None,
        )
        .await
        .context("create the ACME account")?;
    let v = json!({"directory": a.directory(), "credentials": serde_json::to_value(&creds)?});
    files::write_private(&p, serde_json::to_string_pretty(&v)?.as_bytes())?;
    Ok(acct)
}

/// The name a TLS-ALPN-01 validation sends as SNI: the domain, or for an IP address its reverse-DNS name
/// (RFC 8738).
fn alpn_names(ident: &str) -> Vec<String> {
    match ident.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            let o = v4.octets();
            vec![
                ident.to_string(),
                format!("{}.{}.{}.{}.in-addr.arpa", o[3], o[2], o[1], o[0]),
            ]
        }
        Ok(IpAddr::V6(v6)) => {
            let nibbles: Vec<String> = v6
                .octets()
                .iter()
                .rev()
                .flat_map(|b| [format!("{:x}", b & 0xf), format!("{:x}", b >> 4)])
                .collect();
            vec![ident.to_string(), format!("{}.ip6.arpa", nibbles.join("."))]
        }
        Err(_) => vec![ident.to_string()],
    }
}

fn san(ident: &str) -> Result<SanType> {
    Ok(match ident.parse::<IpAddr>() {
        Ok(ip) => SanType::IpAddress(ip),
        Err(_) => SanType::DnsName(
            ident
                .to_string()
                .try_into()
                .map_err(|e| anyhow!("{ident}: {e}"))?,
        ),
    })
}

/// One certificate, through the challenges in order (TLS-ALPN-01 first; HTTP-01 where it is listened for).
async fn issue(
    dir: &Path,
    a: &AcmeConfig,
    certs: &Arc<Certs>,
    tokens: &Http01Tokens,
    http: bool,
) -> Result<listen::CertInfo> {
    super::private_dir(dir, "acme")?;
    let acct = account(dir, a).await?;
    let mut errors = Vec::new();
    for ch in a.challenges() {
        if ch == Challenge::Http01 && !http {
            errors.push("http-01: no HTTP listener".to_string());
            eprintln!("acme: http-01 skipped: no HTTP listener");
            continue;
        }
        match order(&acct, a, ch, certs, tokens).await {
            Ok((pem, key)) => {
                let info = listen::cert_info(&pem)?;
                files::write_private(&acme_dir(dir).join(KEY), key.as_bytes())?;
                std::fs::write(acme_dir(dir).join(CERT), &pem)?;
                certs.set(listen::certified_key(&pem, &key)?);
                let next = renew_at(a, &info);
                write_state(dir, |v| {
                    v["identifier"] = a.identifier.clone().into();
                    v["directory"] = a.directory().into();
                    v["challenge"] = ch.name().into();
                    v["issued_at"] = rfc3339(SystemTime::now()).into();
                    v["not_before"] = rfc3339(info.not_before).into();
                    v["not_after"] = rfc3339(info.not_after).into();
                    v["renew_at"] = rfc3339(next).into();
                    v["serial"] = info.serial.clone().into();
                    if let Some(o) = v.as_object_mut() {
                        o.remove("last_error");
                        o.remove("last_error_at");
                    }
                });
                return Ok(info);
            }
            Err(e) => {
                eprintln!("acme: {} didn't work: {e:#}", ch.name());
                errors.push(format!("{}: {e:#}", ch.name()))
            }
        }
    }
    bail!("no certificate: {}", errors.join("; "))
}

async fn order(
    acct: &Account,
    a: &AcmeConfig,
    ch: Challenge,
    certs: &Arc<Certs>,
    tokens: &Http01Tokens,
) -> Result<(String, String)> {
    let ident = match a.ip() {
        Some(ip) => Identifier::Ip(ip),
        None => Identifier::Dns(a.identifier.clone()),
    };
    let ids = [ident];
    let mut new = NewOrder::new(&ids);
    if let Some(p) = a.profile() {
        new = new.profile(p);
    }
    let mut order = acct.new_order(&new).await.context("new order")?;
    let mut answered_tokens = Vec::new();
    let result = async {
        let mut authzs = order.authorizations();
        while let Some(authz) = authzs.next().await {
            let mut authz = authz.context("authorization")?;
            match authz.status {
                AuthorizationStatus::Valid => continue,
                AuthorizationStatus::Pending => {}
                s => bail!("authorization is {s:?}"),
            }
            let ty = match ch {
                Challenge::TlsAlpn01 => ChallengeType::TlsAlpn01,
                Challenge::Http01 => ChallengeType::Http01,
            };
            let mut c = authz
                .challenge(ty.clone())
                .ok_or_else(|| anyhow!("the CA offers no {} challenge", ch.name()))?;
            let ka = c.key_authorization();
            match ch {
                Challenge::TlsAlpn01 => {
                    let mut p = CertificateParams::default();
                    p.subject_alt_names = vec![san(&a.identifier)?];
                    p.distinguished_name = DistinguishedName::new();
                    p.custom_extensions =
                        vec![CustomExtension::new_acme_identifier(ka.digest().as_ref())];
                    let k = KeyPair::generate()?;
                    let cert = p.self_signed(&k)?;
                    certs.add_challenge(
                        &alpn_names(&a.identifier),
                        listen::certified_key(&cert.pem(), &k.serialize_pem())?,
                    );
                }
                Challenge::Http01 => {
                    tokens
                        .0
                        .lock()
                        .unwrap()
                        .insert(c.token.clone(), ka.as_str().to_string());
                    answered_tokens.push(c.token.clone());
                }
            }
            c.set_ready().await.context("challenge ready")?;
        }
        let retry = RetryPolicy::new().timeout(Duration::from_secs(120));
        let status = order
            .poll_ready(&retry)
            .await
            .context("waiting for validation")?;
        if status != OrderStatus::Ready {
            let why = order
                .state()
                .error
                .as_ref()
                .map(|p| p.to_string())
                .unwrap_or_else(|| format!("order {status:?}"));
            bail!("validation failed: {why}");
        }
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::default();
        p.subject_alt_names = vec![san(&a.identifier)?];
        p.distinguished_name = DistinguishedName::new();
        let csr = p.serialize_request(&key)?;
        order.finalize_csr(csr.der()).await.context("finalize")?;
        let pem = order
            .poll_certificate(&retry)
            .await
            .context("the certificate")?;
        Ok((pem, key.serialize_pem()))
    }
    .await;
    certs.clear_challenges();
    let mut t = tokens.0.lock().unwrap();
    for k in answered_tokens {
        t.remove(&k);
    }
    result
}
