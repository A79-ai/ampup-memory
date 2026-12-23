//! Reading an org's identity provider: its discovery document and its signing keys. An org's admin names
//! the issuer, and the provider's document names the keys' URL, so both are untrusted: the server must
//! not become a way to reach hosts only it can reach (its cloud's metadata service, the private network,
//! itself).
//!
//! Every URL, and every redirect hop, is vetted the same way: https only, no userinfo, and every address
//! its host resolves to must be a public one. The connection is then pinned to the vetted address (the
//! client's resolver answers that address and nothing else, and no proxy is used), so a DNS answer that
//! changes between the check and the connection (rebinding) can't send it elsewhere.
//!
//! An engine in a customer's own network may let orgs' providers be on that network: the operator lists the
//! hosts ([`PrivateIssuers`], `AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS`). A listed host may resolve to a private
//! address (10/8, 172.16/12, 192.168/16, fc00::/7) and nothing else that isn't public: link-local, the cloud
//! metadata service, loopback and the rest stay refused. It is still https, still pinned. The list is the
//! operator's alone; no org admin can add to it. An entry may name the org it is for (`acme=host`): then that
//! host is that org's alone, and any other org's fetch from it is refused, whatever the host is (on this machine
//! too, where local providers are allowed).
//!
//! What goes wrong is logged here, and the caller gets [`UNREADABLE`] whatever it was: refused address,
//! no such host, connection refused, timeout, bad status or bad JSON. The answer is then the same whether
//! or not a host is up, so an org's admin can't use the server to map a network.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::LOCATION;

/// All the caller of an org-provider fetch learns when it fails. The server's log says why.
pub const UNREADABLE: &str =
    "its discovery document or signing keys couldn't be read (the server's log says why)";

/// Redirects followed (each hop vetted like the first URL).
const MAX_REDIRECTS: usize = 3;
/// A discovery document or key set is a few kilobytes.
const MAX_BODY: usize = 1 << 20;
const TIMEOUT: Duration = Duration::from_secs(10);

/// How a provider's URLs are fetched.
#[derive(Clone, Debug)]
pub enum FetchPolicy {
    /// The operator configured it (the server's own provider, IAP): read as it is.
    Trusted,
    /// An org's admin named it: vetted, pinned, generic errors. `allow_loopback`
    /// (`AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS`) also lets it be on this machine, over http too; `private`, on the
    /// hosts the operator listed in the customer's network for `org` (the org whose provider it is) or for
    /// every org.
    Vetted {
        allow_loopback: bool,
        private: Option<Arc<PrivateIssuers>>,
        org: Option<String>,
    },
}

/// The hosts on its own network an engine's operator lets orgs' providers be on
/// (`AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS`), each for every org or for the orgs its entries name, and the CA their
/// certificates chain to, if it isn't a public one (`AMPUP_MEMORY_PRIVATE_ISSUER_CA`). The CA is trusted on
/// connections to those hosts alone.
#[derive(Clone, Default)]
pub struct PrivateIssuers {
    hosts: Vec<Listed>,
    ca: Vec<reqwest::Certificate>,
}

/// One entry of the list.
#[derive(Clone, Debug, PartialEq)]
struct Listed {
    /// The org it is for (`org=host`); none, every org's.
    org: Option<String>,
    /// `host:port` as the URL parser writes them: lowercase, punycode, IPv6 in brackets. A listed host opens
    /// that one port (443 unless the entry names another), not the host's every service.
    host: String,
}

impl std::fmt::Debug for PrivateIssuers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrivateIssuers")
            .field("hosts", &self.describe())
            .field("ca", &self.ca.len())
            .finish()
    }
}

impl PrivateIssuers {
    /// `hosts`, comma-separated entries, each `host` or `host:port` (no scheme, path or wildcard; port 443 unless
    /// named) for every org, or `org=host` / `org=host:port` for that org alone (a host for two orgs is listed once
    /// for each); and `ca_pem`, PEM certificates. A malformed entry fails: a typo shouldn't quietly leave the
    /// provider refused. An org that doesn't exist (yet) is no error.
    pub fn new(hosts: &str, ca_pem: Option<&[u8]>) -> Result<Self> {
        let mut parsed = vec![];
        for entry in hosts.split(',').map(str::trim).filter(|h| !h.is_empty()) {
            let bad = || {
                anyhow::anyhow!(
                    "AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS: {entry:?} is not a host, host:port, org=host or org=host:port \
                     (no scheme, path or wildcard)"
                )
            };
            let (org, h) = match entry.split_once('=') {
                Some((org, h)) => {
                    let org = org.trim();
                    anyhow::ensure!(
                        !org.is_empty()
                            && org
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)),
                        bad()
                    );
                    (Some(org.to_string()), h.trim())
                }
                None => (None, entry),
            };
            anyhow::ensure!(
                !h.is_empty()
                    && !h.ends_with(':')
                    && !h.contains(['/', '\\', '*', '@', '?', '#', '=']),
                bad()
            );
            let url = Url::parse(&format!("https://{h}")).map_err(|_| bad())?;
            anyhow::ensure!(
                url.path() == "/" && url.query().is_none() && url.fragment().is_none(),
                bad()
            );
            let host = listing(&url).ok_or_else(bad)?;
            parsed.push(Listed { org, host });
        }
        anyhow::ensure!(
            !parsed.is_empty() || ca_pem.is_none(),
            "AMPUP_MEMORY_PRIVATE_ISSUER_CA needs AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS"
        );
        let ca = match ca_pem {
            Some(pem) => {
                let certs = reqwest::Certificate::from_pem_bundle(pem)
                    .context(crate::settings::PRIVATE_ISSUER_CA.name)?;
                anyhow::ensure!(
                    !certs.is_empty(),
                    "AMPUP_MEMORY_PRIVATE_ISSUER_CA holds no certificate"
                );
                certs
            }
            None => vec![],
        };
        Ok(PrivateIssuers { hosts: parsed, ca })
    }

    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    /// Each entry as the server's log shows it: `host:port`, or `host:port (org)`.
    pub fn describe(&self) -> Vec<String> {
        self.hosts
            .iter()
            .map(|l| match &l.org {
                Some(o) => format!("{} ({o})", l.host),
                None => l.host.clone(),
            })
            .collect()
    }

    /// Whether `url`'s host and port are listed for `org`'s provider: by an entry for every org, or for it.
    fn lists(&self, url: &Url, org: Option<&str>) -> bool {
        listing(url).is_some_and(|h| {
            self.hosts
                .iter()
                .any(|l| l.host == h && (l.org.is_none() || l.org.as_deref() == org))
        })
    }

    /// Whether `url`'s host and port are listed for other orgs alone, so `org`'s provider may not be there.
    fn kept_from(&self, url: &Url, org: Option<&str>) -> bool {
        listing(url).is_some_and(|h| self.hosts.iter().any(|l| l.host == h))
            && !self.lists(url, org)
    }
}

/// `url`'s `host:port` as [`PrivateIssuers`] lists it (a trailing dot dropped, the scheme's port if none is named).
fn listing(url: &Url) -> Option<String> {
    let host = url.host()?.to_string();
    let host = host.trim_end_matches('.');
    let port = url.port_or_known_default()?;
    (!host.is_empty()).then(|| format!("{host}:{port}"))
}

impl FetchPolicy {
    /// Read `url` as JSON. `what` names it in the server's log.
    pub async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        what: &str,
    ) -> Result<T> {
        match self {
            FetchPolicy::Trusted => trusted_get(url).await.context(what.to_string()),
            FetchPolicy::Vetted {
                allow_loopback,
                private,
                org,
            } => match vetted_get(url, *allow_loopback, private.as_deref(), org.as_deref()).await {
                Ok(v) => Ok(v),
                Err(e) => {
                    eprintln!("org identity provider: {what} at {url}: {e:#}");
                    Err(anyhow::anyhow!(UNREADABLE))
                }
            },
        }
    }
}

/// For reading an operator-configured provider: no redirects, and a provider that hangs doesn't hang
/// requests for long.
fn provider_http() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .build()
        .expect("http client")
}

async fn trusted_get<T: serde::de::DeserializeOwned>(url: &str) -> Result<T> {
    Ok(provider_http()
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn vetted_get<T: serde::de::DeserializeOwned>(
    url: &str,
    allow_loopback: bool,
    private: Option<&PrivateIssuers>,
    org: Option<&str>,
) -> Result<T> {
    let url = Url::parse(url).context("not a URL")?;
    let got = vetted_fetch(
        url,
        allow_loopback,
        private,
        org,
        MAX_BODY,
        MAX_REDIRECTS,
        None,
    )
    .await
    .map_err(|e| match e {
        Failed::Refused(e) | Failed::Other(e) => e,
    })?;
    Ok(serde_json::from_slice(&got.body)?)
}

/// What a vetted fetch read: where it ended up (after redirects), what the server called it, and its bytes.
pub struct Fetched {
    pub url: Url,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Why a vetted fetch failed: the URL (or a redirect) named a place it may not go, or anything else.
enum Failed {
    Refused(anyhow::Error),
    Other(anyhow::Error),
}

/// Fetch `url` and each redirect, every hop vetted ([`vet`]) and its connection pinned to the vetted address:
/// at most `max_body` bytes and `max_redirects` redirects. `org`: whose provider it is, for the hosts listed
/// for some orgs alone.
async fn vetted_fetch(
    mut url: Url,
    allow_loopback: bool,
    private: Option<&PrivateIssuers>,
    org: Option<&str>,
    max_body: usize,
    max_redirects: usize,
    agent: Option<&str>,
) -> std::result::Result<Fetched, Failed> {
    for _ in 0..=max_redirects {
        // A host listed for other orgs alone is theirs: refused before it is resolved, wherever it is.
        if private.is_some_and(|p| p.kept_from(&url, org)) {
            return Err(Failed::Refused(anyhow::anyhow!(
                "{} is listed for other orgs' providers alone (AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS)",
                url.host_str().unwrap_or_default()
            )));
        }
        let listed = private.filter(|p| p.lists(&url, org));
        let addr = vet(&url, allow_loopback, listed.is_some())
            .await
            .map_err(Failed::Refused)?;
        let mut client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            // An org admin names this URL, so the machine's own roots stay out: public roots, and the
            // operator's CA for a host they listed, are all it trusts.
            .tls_built_in_native_certs(false)
            // A proxy would resolve the name itself, after the check.
            .no_proxy()
            .dns_resolver(Arc::new(Pinned(addr)));
        if let Some(a) = agent {
            client = client.user_agent(a);
        }
        // The operator's CA, on this hop alone, and only to a host they listed.
        for ca in listed.map(|p| p.ca.as_slice()).unwrap_or_default() {
            client = client.add_root_certificate(ca.clone());
        }
        let other = |e: reqwest::Error| Failed::Other(e.into());
        let mut r = client
            .build()
            .map_err(other)?
            .get(url.clone())
            .send()
            .await
            .map_err(other)?;
        if r.status().is_redirection() {
            let to = r
                .headers()
                .get(LOCATION)
                .and_then(|l| l.to_str().ok())
                .ok_or_else(|| Failed::Other(anyhow::anyhow!("a redirect without a Location")))?;
            url = url
                .join(to)
                .map_err(|_| Failed::Other(anyhow::anyhow!("a redirect to a bad URL")))?;
            continue;
        }
        let status = r.status();
        if !status.is_success() {
            return Err(Failed::Other(anyhow::anyhow!("HTTP {status}")));
        }
        let content_type = r
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mut body = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(other)? {
            body.extend_from_slice(&chunk);
            if body.len() > max_body {
                return Err(Failed::Other(anyhow::anyhow!(
                    "the answer is over {max_body} bytes"
                )));
            }
        }
        return Ok(Fetched {
            url,
            content_type,
            body,
        });
    }
    Err(Failed::Other(anyhow::anyhow!(
        "more than {max_redirects} redirects"
    )))
}

/// All a person learns when a page they named is somewhere the server may not fetch from (this machine, the
/// private network, the cloud's metadata service) or its name doesn't resolve: the same words whatever the host
/// and whether or not it is up, so the server maps no network. The server's log says why.
pub const NOT_PUBLIC: &str = "it couldn't be fetched: only public https pages are read";

/// Redirects a public page may take.
const PAGE_REDIRECTS: usize = 5;

/// A public web page a person named (Studio's Import, `/learn`'s `url` item): vetted as an org's provider is
/// ([`vet`]: https, no credentials, every address public, every redirect vetted, the connection pinned), at most
/// `max_body` bytes. Err is what the person is told: [`NOT_PUBLIC`] for anywhere the server may not go, else the
/// public host's own answer (its status, too large, too many redirects, unreachable).
pub async fn fetch_public(
    url: &str,
    max_body: usize,
    agent: &str,
) -> std::result::Result<Fetched, String> {
    let Ok(parsed) = Url::parse(url.trim()) else {
        return Err("it isn't a URL (https://...)".into());
    };
    if parsed.scheme() == "http" {
        return Err("only https links are read".into());
    }
    // Never the operator's private issuer hosts: those are for orgs' providers.
    match vetted_fetch(
        parsed,
        false,
        None,
        None,
        max_body,
        PAGE_REDIRECTS,
        Some(agent),
    )
    .await
    {
        Ok(f) => Ok(f),
        Err(Failed::Refused(e)) => {
            eprintln!("web import: {url}: {e:#}");
            Err(NOT_PUBLIC.into())
        }
        Err(Failed::Other(e)) => {
            let e = format!("{e:#}");
            Err(
                if e.starts_with("HTTP ") || e.contains("bytes") || e.contains("redirect") {
                    format!("the page couldn't be read ({e})")
                } else {
                    eprintln!("web import: {url}: {e}");
                    "the page couldn't be reached".into()
                },
            )
        }
    }
}

/// Posts `body` (JSON) to `url`, an address an org's admin named (a webhook): vetted and pinned as an org's
/// provider is ([`vet`]: https, every address its host resolves to a public one; with `allow_loopback`, this
/// machine too, over http), no redirect followed, no proxy. Answers the status; what went wrong is logged (the host
/// alone, never the URL: it may hold a token), and the caller learns only that it failed.
pub async fn post_vetted(url: &str, body: &str, allow_loopback: bool) -> Result<u16> {
    let parsed = Url::parse(url).context("not a URL")?;
    let host = parsed.host_str().unwrap_or_default().to_string();
    let sent = async {
        let addr = vet(&parsed, allow_loopback, false).await?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .tls_built_in_native_certs(false)
            .no_proxy()
            .dns_resolver(Arc::new(Pinned(addr)))
            .build()?;
        let r = client
            .post(parsed.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        anyhow::Ok(r.status().as_u16())
    };
    match sent.await {
        Ok(s) => Ok(s),
        Err(e) => {
            eprintln!("webhook to {host}: {e:#}");
            Err(anyhow::anyhow!("the webhook couldn't be reached"))
        }
    }
}

/// The one address `url` may be fetched from, or why it may not be fetched at all. `listed`: the operator
/// listed its host ([`PrivateIssuers`]), so it may also be on the private network ([`private_network`]).
async fn vet(url: &Url, allow_loopback: bool, listed: bool) -> Result<SocketAddr> {
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "credentials in the URL"
    );
    let http = match url.scheme() {
        "https" => false,
        "http" if allow_loopback => true,
        s => anyhow::bail!("scheme {s}: only https"),
    };
    let port = url.port_or_known_default().context("no port")?;
    // The URL parser has already read decimal, octal and hex IPv4 forms (`2130706433`, `0177.0.0.1`,
    // `0x7f.1`) as the address they mean.
    let addrs: Vec<IpAddr> = match url.host().context("no host")? {
        url::Host::Ipv4(ip) => vec![IpAddr::V4(ip)],
        url::Host::Ipv6(ip) => vec![IpAddr::V6(ip)],
        url::Host::Domain(d) => tokio::time::timeout(TIMEOUT, tokio::net::lookup_host((d, port)))
            .await
            .with_context(|| format!("resolving {d} timed out"))?
            .with_context(|| format!("resolving {d}"))?
            .map(|a| a.ip())
            .collect(),
    };
    anyhow::ensure!(!addrs.is_empty(), "the host has no address");
    // Every address must pass, not just one: the connection would otherwise be free to try the others.
    for ip in &addrs {
        let local = allow_loopback && is_loopback(*ip);
        let lifted = local || (listed && private_network(*ip));
        if let Some(why) = refused(*ip).filter(|_| !lifted) {
            anyhow::bail!("{ip} is {why}");
        }
        anyhow::ensure!(!http || local, "http to {ip}, which isn't this machine");
    }
    Ok(SocketAddr::new(addrs[0], port))
}

/// The resolver of a vetted fetch: whatever the name, the vetted address.
struct Pinned(SocketAddr);

impl Resolve for Pinned {
    fn resolve(&self, _: Name) -> Resolving {
        let addr = self.0;
        Box::pin(async move { Ok(Box::new(std::iter::once(addr)) as Addrs) })
    }
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Whether `ip` is on a private network a listed host may be on: 10/8, 172.16/12, 192.168/16, fc00::/7
/// (and those IPv4 ones written as IPv6), less the cloud metadata service's address in them (AWS's
/// fd00:ec2::254, GCP's fd20:ce::254). Link-local, loopback, CGNAT and the rest are no listed host's either.
fn private_network(ip: IpAddr) -> bool {
    let v4 = |ip: Ipv4Addr| matches!(ip.octets(), [10, ..] | [192, 168, ..] | [172, 16..=31, ..]);
    match ip {
        IpAddr::V4(ip) => v4(ip),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(m) => v4(m),
            None => {
                ip.segments()[0] & 0xfe00 == 0xfc00
                    && ip != Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
                    && ip != Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254)
            }
        },
    }
}

/// Why `ip` is no place for the server to fetch from, if it isn't a public address.
pub fn refused(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => refused_v4(v4),
        IpAddr::V6(v6) => refused_v6(v6),
    }
}

fn refused_v4(ip: Ipv4Addr) -> Option<&'static str> {
    Some(match ip.octets() {
        [0, ..] => "unspecified (0.0.0.0/8)",
        [10, ..] => "private (10.0.0.0/8)",
        [100, b, ..] if (64..128).contains(&b) => "shared address space (CGNAT, 100.64.0.0/10)",
        [127, ..] => "loopback (127.0.0.0/8)",
        [169, 254, ..] => "link-local (169.254.0.0/16, the cloud metadata service's)",
        // A public address, but Azure's VMs reach their host's wireserver (metadata, extensions) on it.
        [168, 63, 129, 16] => "Azure's wireserver (168.63.129.16)",
        [172, b, ..] if (16..32).contains(&b) => "private (172.16.0.0/12)",
        [192, 0, 0, _] => "IETF protocol assignments (192.0.0.0/24)",
        [192, 0, 2, _] | [198, 51, 100, _] | [203, 0, 113, _] => "documentation",
        [192, 88, 99, _] => "6to4 relay anycast (192.88.99.0/24)",
        [192, 168, ..] => "private (192.168.0.0/16)",
        [198, 18 | 19, ..] => "benchmarking (198.18.0.0/15)",
        [224..=239, ..] => "multicast (224.0.0.0/4)",
        [240..=255, ..] => "reserved or broadcast (240.0.0.0/4)",
        _ => return None,
    })
}

fn refused_v6(ip: Ipv6Addr) -> Option<&'static str> {
    let s = ip.segments();
    let embedded = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
    match s {
        // IPv4-mapped (::ffff:a.b.c.d) and IPv4-translated (::ffff:0:a.b.c.d): the IPv4 address decides.
        [0, 0, 0, 0, 0, 0xffff, hi, lo] | [0, 0, 0, 0, 0xffff, 0, hi, lo] => {
            refused_v4(embedded(hi, lo))
        }
        // ::, ::1 and the deprecated IPv4-compatible ::a.b.c.d.
        [0, 0, 0, 0, 0, 0, _, _] => Some("unspecified, loopback or IPv4-compatible (::/96)"),
        // NAT64 (64:ff9b::/96) reaches the IPv4 address it embeds.
        [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => refused_v4(embedded(hi, lo)),
        // 6to4 (2002::/16) embeds an IPv4 address too.
        [0x2002, hi, lo, ..] => refused_v4(embedded(hi, lo)),
        // Teredo (2001::/32) embeds an obfuscated one: no IdP is reached that way.
        [0x2001, 0, ..] => Some("Teredo (2001::/32)"),
        [0x2001, 0xdb8, ..] => Some("documentation (2001:db8::/32)"),
        [0x2001, 2, 0, ..] => Some("benchmarking (2001:2::/48)"),
        [x, ..] if x & 0xfe00 == 0xfc00 => Some("unique local (fc00::/7)"),
        [x, ..] if x & 0xffc0 == 0xfe80 => Some("link-local (fe80::/10)"),
        [x, ..] if x & 0xffc0 == 0xfec0 => Some("site-local (fec0::/10)"),
        [x, ..] if x & 0xff00 == 0xff00 => Some("multicast (ff00::/8)"),
        // Global unicast is 2000::/3; anything else (discard-only 100::/64, local NAT64, ...) is not.
        [x, ..] if x & 0xe000 != 0x2000 => Some("not global unicast (outside 2000::/3)"),
        _ => None,
    }
}
