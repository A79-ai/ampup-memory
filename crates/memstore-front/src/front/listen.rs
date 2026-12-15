//! The front's listeners, and the accept loops that hand each connection to the proxy: the TLS one (the certificate
//! in use, swapped in place when it renews, and the TLS-ALPN-01 challenge certificates while an ACME order is under
//! way), and the plain-HTTP one on 127.0.0.1 that tailscaled ends TLS for and proxies to, with the cap on requests
//! under way per client behind it.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

use super::Limits;
use super::proxy::{App, Peer, ViaTailscale};

/// The ALPN protocol of TLS-ALPN-01 (RFC 8737).
pub const ACME_TLS_ALPN: &[u8] = b"acme-tls/1";

/// The certificates the listener serves.
#[derive(Default, Debug)]
pub struct Certs {
    current: RwLock<Option<Arc<CertifiedKey>>>,
    /// TLS-ALPN-01 challenge certificates, by the SNI the CA sends (the name, or for an IP address its reverse-DNS
    /// name, RFC 8738).
    challenges: RwLock<HashMap<String, Arc<CertifiedKey>>>,
}

impl Certs {
    pub fn set(&self, k: Arc<CertifiedKey>) {
        *self.current.write().unwrap() = Some(k);
    }

    pub fn has_current(&self) -> bool {
        self.current.read().unwrap().is_some()
    }

    pub fn add_challenge(&self, names: &[String], k: Arc<CertifiedKey>) {
        let mut c = self.challenges.write().unwrap();
        for n in names {
            c.insert(n.to_ascii_lowercase(), k.clone());
        }
    }

    pub fn clear_challenges(&self) {
        self.challenges.write().unwrap().clear();
    }
}

impl ResolvesServerCert for Certs {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let acme = hello
            .alpn()
            .is_some_and(|mut a| a.any(|p| p == ACME_TLS_ALPN));
        if acme {
            let c = self.challenges.read().unwrap();
            let by_name = hello
                .server_name()
                .and_then(|n| c.get(&n.to_ascii_lowercase()).cloned());
            // One order at a time: where the SNI names nothing known, the one challenge under way.
            return by_name.or_else(|| {
                let mut v = c.values();
                match (v.next(), v.next()) {
                    (Some(k), None) => Some(k.clone()),
                    _ => None,
                }
            });
        }
        self.current.read().unwrap().clone()
    }
}

/// A certificate chain and its key, from PEM.
pub fn certified_key(chain_pem: &str, key_pem: &str) -> Result<Arc<CertifiedKey>> {
    let chain: Vec<_> = CertificateDer::pem_slice_iter(chain_pem.as_bytes())
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| anyhow!("certificate PEM: {e}"))?;
    if chain.is_empty() {
        return Err(anyhow!("no certificate in the PEM"));
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
        .map_err(|e| anyhow!("no private key in the PEM: {e}"))?;
    let signing = rustls::crypto::ring::sign::any_supported_type(&key).context("the key")?;
    Ok(Arc::new(CertifiedKey::new(chain, signing)))
}

/// What a certificate says about itself.
#[derive(Debug, Clone)]
pub struct CertInfo {
    pub not_before: SystemTime,
    pub not_after: SystemTime,
    /// Its subject alternative names (DNS names and IP addresses), as text.
    pub names: Vec<String>,
    pub serial: String,
}

impl CertInfo {
    pub fn lifetime(&self) -> Duration {
        self.not_after
            .duration_since(self.not_before)
            .unwrap_or_default()
    }
}

/// The first certificate in `pem`, read.
pub fn cert_info(pem: &str) -> Result<CertInfo> {
    let (_, p) =
        x509_parser::pem::parse_x509_pem(pem.as_bytes()).map_err(|e| anyhow!("PEM: {e}"))?;
    let cert = p.parse_x509().map_err(|e| anyhow!("certificate: {e}"))?;
    let at = |t: x509_parser::time::ASN1Time| {
        SystemTime::UNIX_EPOCH + Duration::from_secs(t.timestamp().max(0) as u64)
    };
    let mut names = Vec::new();
    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for n in &san.value.general_names {
            match n {
                x509_parser::extensions::GeneralName::DNSName(d) => names.push(d.to_string()),
                x509_parser::extensions::GeneralName::IPAddress(b) => match b.len() {
                    4 => names.push(std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string()),
                    16 => {
                        let a: [u8; 16] = (*b).try_into().unwrap_or([0; 16]);
                        names.push(std::net::Ipv6Addr::from(a).to_string())
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    Ok(CertInfo {
        not_before: at(cert.validity().not_before),
        not_after: at(cert.validity().not_after),
        names,
        serial: cert.raw_serial_as_string(),
    })
}

fn server_config(certs: Arc<Certs>) -> Result<Arc<rustls::ServerConfig>> {
    // ring has no post-quantum key exchange (rustls 0.23.49 deprecates its default_provider for that); moving to
    // aws-lc-rs changes every TLS connection the front makes, so it is a change of its own.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let mut c = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .context("TLS versions")?
        .with_no_client_auth()
        .with_cert_resolver(certs);
    c.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec(), ACME_TLS_ALPN.to_vec()];
    Ok(Arc::new(c))
}

/// Accepts connections on `listener` until the process is told to stop: TLS (within the header timeout), then
/// HTTP/1.1 or HTTP/2 to the proxy. A TLS-ALPN-01 validation gets its challenge certificate and is closed.
pub async fn serve(
    listener: TcpListener,
    certs: Arc<Certs>,
    app: App,
    limits: &Limits,
) -> Result<()> {
    let acceptor = TlsAcceptor::from(server_config(certs)?);
    let slots = Arc::new(Semaphore::new(limits.max_connections.max(1)));
    let per_ip = PerIp::new(limits.max_connections_per_ip.max(1));
    let handshake = Duration::from_secs(limits.header_timeout_secs.max(1));
    let idle = Duration::from_secs(limits.idle_timeout_secs.max(1));
    // How long a closing connection may take to finish what it has under way.
    let drain = Duration::from_secs(limits.response_timeout_secs.max(1) + 60);
    let router = app.router();
    let stop = shutdown_signal();
    tokio::pin!(stop);
    loop {
        let (tcp, peer) = tokio::select! {
            _ = &mut stop => {
                eprintln!("front: stopping");
                return Ok(());
            }
            a = listener.accept() => match a {
                Ok(a) => a,
                Err(e) => {
                    eprintln!("front: accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            // Full: closed at once rather than queued.
            drop(tcp);
            continue;
        };
        let Some(ip_slot) = per_ip.take(super::ratelimit::client_key(peer.ip())) else {
            drop(tcp);
            continue;
        };
        let _ = tcp.set_nodelay(true);
        let (acceptor, router) = (acceptor.clone(), router.clone());
        tokio::spawn(async move {
            let _slots = (slot, ip_slot);
            let tls = match tokio::time::timeout(handshake, acceptor.accept(tcp)).await {
                Ok(Ok(t)) => t,
                _ => return,
            };
            if tls.get_ref().1.alpn_protocol() == Some(ACME_TLS_ALPN) {
                // The CA saw the challenge certificate in the handshake: nothing more is said.
                return;
            }
            let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
            serve_connection(tls, h2, false, peer, router, handshake, idle, drain).await;
        });
    }
}

/// Longer than tailscaled keeps an idle backend connection (90 s), so tailscaled is the one that closes it.
const TAILSCALED_IDLE: Duration = Duration::from_secs(120);

/// Accepts tailscaled's connections on `listener` (on 127.0.0.1) until the process is told to stop: plain HTTP/1.1
/// (tailscaled ends TLS, and speaks HTTP/1.1 to an `http://` backend). tailscaled keeps a pool of connections that
/// carry many clients' requests, so there is no per-IP cap on connections here: each request is the client
/// tailscaled names (see [`forwarded_client`]), and the guard caps requests under way per client instead.
pub async fn serve_plain(listener: TcpListener, app: App, limits: &Limits) -> Result<()> {
    let slots = Arc::new(Semaphore::new(limits.max_connections.max(1)));
    // tailscaled keeps an idle connection to its backend for 90 s and sends each request on one it holds: closing
    // idle ones sooner (the header timeout also ends an idle HTTP/1.1 connection) would race its next POST into a
    // 502. Only tailscaled and this machine's processes reach this listener, and tailscaled sends whole heads.
    let header = Duration::from_secs(limits.header_timeout_secs.max(1)).max(TAILSCALED_IDLE);
    let idle = Duration::from_secs(limits.idle_timeout_secs.max(1));
    let drain = Duration::from_secs(limits.response_timeout_secs.max(1) + 60);
    let router = app.router();
    let stop = shutdown_signal();
    tokio::pin!(stop);
    loop {
        let (tcp, peer) = tokio::select! {
            _ = &mut stop => return Ok(()),
            a = listener.accept() => match a {
                Ok(a) => a,
                Err(e) => {
                    eprintln!("front: accept (tailscale): {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            drop(tcp);
            continue;
        };
        let _ = tcp.set_nodelay(true);
        let router = router.clone();
        tokio::spawn(async move {
            let _slot = slot;
            serve_connection(tcp, false, true, peer, router, header, idle, drain).await;
        });
    }
}

/// The client of a request that came through tailscaled: the address in the last `X-Forwarded-For` entry, which
/// tailscaled sets (it replaces whatever the client sent) to the source of the connection it took, the internet
/// client for Funnel, the tailnet device for serve. Only for a connection from loopback (tailscaled's); otherwise,
/// and where there is no usable header, the connection's peer.
pub fn forwarded_client(h: &hyper::HeaderMap, peer: SocketAddr) -> SocketAddr {
    if !peer.ip().is_loopback() {
        return peer;
    }
    h.get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .map(|v| v.trim().trim_start_matches('[').trim_end_matches(']'))
        .and_then(|v| v.split('%').next())
        .and_then(|v| v.parse::<std::net::IpAddr>().ok())
        .map(|ip| SocketAddr::new(ip, 0))
        .unwrap_or(peer)
}

/// Connections open per client ([`super::ratelimit::client_key`]: an IPv4 address, an IPv6 /64), each held by a [`IpSlot`] that gives its place back when dropped.
#[derive(Clone)]
pub(super) struct PerIp {
    max: usize,
    open: Arc<std::sync::Mutex<HashMap<std::net::IpAddr, usize>>>,
}

pub(super) struct IpSlot {
    ip: std::net::IpAddr,
    open: Arc<std::sync::Mutex<HashMap<std::net::IpAddr, usize>>>,
}

impl PerIp {
    pub(super) fn new(max: usize) -> Self {
        PerIp {
            max,
            open: Default::default(),
        }
    }

    pub(super) fn take(&self, ip: std::net::IpAddr) -> Option<IpSlot> {
        let mut m = self.open.lock().unwrap();
        let n = m.entry(ip).or_insert(0);
        if *n >= self.max {
            return None;
        }
        *n += 1;
        Some(IpSlot {
            ip,
            open: self.open.clone(),
        })
    }
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let mut m = self.open.lock().unwrap();
        if let Some(n) = m.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.ip);
            }
        }
    }
}

/// HTTP/2 where the client chose it in ALPN, else HTTP/1.1 (no guessing from the first bytes, which would wait on
/// an idle connection without a timeout). HTTP/1.1 waits at most `header_timeout` for a request's headers, idle
/// keep-alive connections included; HTTP/2 pings an idle connection and drops one that doesn't answer, and closes
/// one that starts no request for `idle` (a client answering pings would otherwise hold its slot for ever), letting
/// what it has under way finish within `drain`.
#[allow(clippy::too_many_arguments)]
async fn serve_connection<S>(
    io: S,
    h2: bool,
    tailscale: bool,
    peer: SocketAddr,
    router: axum::Router,
    header_timeout: Duration,
    idle: Duration,
    drain: Duration,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let opened = Instant::now();
    // When a request last started or ended, in milliseconds since the connection opened, and how many are under way
    // (a response counts until its body is sent or dropped, so a long stream keeps the connection busy).
    let last = Arc::new(AtomicU64::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let (seen, busy) = (last.clone(), active.clone());
    let svc = tower::service_fn(move |mut req: hyper::Request<Incoming>| {
        if tailscale {
            let client = forwarded_client(req.headers(), peer);
            req.extensions_mut().insert(Peer(client));
            req.extensions_mut().insert(ViaTailscale);
        } else {
            req.extensions_mut().insert(Peer(peer));
        }
        let guard = InFlight::start(&busy, &seen, opened);
        let router = router.clone();
        async move {
            let resp = tower::ServiceExt::oneshot(router, req).await?;
            Ok::<_, std::convert::Infallible>(resp.map(|body| {
                axum::body::Body::new(Tracked {
                    body,
                    _guard: guard,
                })
            }))
        }
    });
    let svc = TowerToHyperService::new(svc);
    let io = TokioIo::new(io);
    if h2 {
        let conn = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .timer(TokioTimer::new())
            .keep_alive_interval(Some(Duration::from_secs(30)))
            .keep_alive_timeout(Duration::from_secs(20))
            .max_concurrent_streams(64)
            .max_header_list_size(super::MAX_HEADER_BYTES as u32)
            .serve_connection(io, svc);
        tokio::pin!(conn);
        let mut closing: Option<Instant> = None;
        let tick = (idle / 4).clamp(Duration::from_millis(250), Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = conn.as_mut() => return,
                _ = tokio::time::sleep(tick) => {}
            }
            let in_flight = active.load(Ordering::Relaxed);
            match closing {
                None => {
                    let quiet = opened
                        .elapsed()
                        .saturating_sub(Duration::from_millis(last.load(Ordering::Relaxed)));
                    if in_flight == 0 && quiet >= idle {
                        conn.as_mut().graceful_shutdown();
                        closing = Some(Instant::now());
                    }
                }
                // Nothing under way: the GOAWAY has had a tick to go out, and a client that never answers the
                // shutdown's PING does not get to hold the connection.
                Some(_) if active.load(Ordering::Relaxed) == 0 => return,
                Some(at) if at.elapsed() >= drain => return,
                Some(_) => {}
            }
        }
    } else {
        let _ = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(header_timeout)
            .max_buf_size(super::MAX_HEADER_BYTES)
            .serve_connection(io, svc)
            .await;
    }
}

/// One request under way on a connection: counted from when it arrives until its response body is done or dropped.
struct InFlight {
    active: Arc<AtomicUsize>,
    last: Arc<AtomicU64>,
    opened: Instant,
}

impl InFlight {
    fn start(active: &Arc<AtomicUsize>, last: &Arc<AtomicU64>, opened: Instant) -> Self {
        active.fetch_add(1, Ordering::Relaxed);
        last.store(opened.elapsed().as_millis() as u64, Ordering::Relaxed);
        InFlight {
            active: active.clone(),
            last: last.clone(),
            opened,
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.last
            .store(self.opened.elapsed().as_millis() as u64, Ordering::Relaxed);
        self.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A response body that holds its request's [`InFlight`] until it is sent or dropped.
struct Tracked {
    body: axum::body::Body,
    _guard: InFlight,
}

impl hyper::body::Body for Tracked {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

/// SIGTERM (launchd stopping it) or Ctrl-C.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => {
                    let _ = tokio::signal::ctrl_c().await;
                    return;
                }
            };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
