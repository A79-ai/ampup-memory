//! The front's listener: the plain-HTTP one on 127.0.0.1 that tailscaled ends TLS for and proxies to, the cap on
//! requests under way per client behind it, and the accept loop that hands each connection to the proxy.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::Result;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use super::Limits;
use super::proxy::{App, Peer, ViaTailscale};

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
