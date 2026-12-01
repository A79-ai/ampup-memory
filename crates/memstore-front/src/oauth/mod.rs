//! OAuth for cloud apps (Claude, ChatGPT, the Gemini app, Meta's Muse) and device pairing, as the MCP authorization
//! spec (2025-11-25) asks of an authorization server and a protected resource:
//!
//! - RFC 9728 protected resource metadata at `/.well-known/oauth-protected-resource` (and `…/mcp`); the front's 401s
//!   point there in `WWW-Authenticate`.
//! - RFC 8414 authorization server metadata at `/.well-known/oauth-authorization-server`.
//! - Authorization code with PKCE (S256 only), RFC 9207 `iss` on every authorization response, RFC 8707 resources
//!   (this server, or its `/mcp`), short-lived access tokens and rotating refresh tokens (a reused one revokes its
//!   whole family).
//! - Clients by Client ID Metadata Document (an https `client_id`, fetched and checked) or by Dynamic Client
//!   Registration (RFC 7591), and RFC 7009 revocation.
//!
//! Registration and authorization are answered only during a pairing window (`connect`), and a request is approved
//! only by typing the six digits its browser page shows into the `connect` terminal on the Mac: there is no login
//! page, password or passkey. An approved request gets its own engine Reader key (so writes from cloud apps are
//! refused by the engine); its access tokens stand for that key ([`token_to_engine_key`]), which the front forwards
//! with. State is in `<dir>/oauth/` ([`store`]).

pub mod check;
pub mod cimd;
pub mod cli;
pub mod keys;
pub mod page;
mod server;
pub mod store;

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub use server::router;

/// The one scope: reading the memory. A cloud app's writes wait for the person's approval (its key is a held Reader
/// key), or are refused by an engine without held keys.
pub const SCOPE: &str = "memory:read";

/// What the OAuth routes and the token swap read: the data directory (its client and token stores) and the
/// engine's local port (where keys are minted and revoked, on loopback).
#[derive(Clone, Debug)]
pub struct OauthState {
    pub dir: PathBuf,
    pub engine_port: u16,
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    cimd: Arc<cimd::Cache>,
    /// The store as last read, with the identity of the file it was read from.
    store: Mutex<Option<(FileId, Arc<store::Store>)>>,
    sealer: Mutex<Option<Arc<store::Sealer>>>,
    /// Registrations and authorization requests per client address in the open window: (window, address) →
    /// (registrations, requests).
    peers: Mutex<HashMap<(String, IpAddr), (u32, u32)>>,
}

type FileId = (std::time::SystemTime, u64, u64);

impl std::fmt::Debug for store::Sealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sealer")
    }
}

impl OauthState {
    pub fn new(dir: PathBuf, engine_port: u16) -> Self {
        OauthState {
            dir,
            engine_port,
            inner: Arc::default(),
        }
    }

    /// The store as it is on disk now: re-read whenever the file changed (a `devices revoke` from another process
    /// shows at once).
    fn current(&self) -> Option<Arc<store::Store>> {
        let p = store::store_path(&self.dir);
        let m = std::fs::metadata(&p).ok()?;
        let id: FileId = (m.modified().ok()?, m.len(), file_ino(&m));
        let mut cached = self.inner.store.lock().unwrap();
        if let Some((cid, s)) = cached.as_ref()
            && *cid == id
        {
            return Some(s.clone());
        }
        let s = Arc::new(store::read(&self.dir).ok()?);
        *cached = Some((id, s.clone()));
        Some(s)
    }

    /// Counts a registration (`registration`) or an authorization request from `ip` in the window `window`: false,
    /// counting nothing, once that address has had `max` of them there. Counts of other windows are dropped.
    fn peer_take(&self, window: &str, ip: Option<IpAddr>, registration: bool, max: u32) -> bool {
        let Some(ip) = ip else {
            return true;
        };
        let mut m = self.inner.peers.lock().unwrap();
        m.retain(|(w, _), _| w == window);
        let e = m
            .entry((window.to_string(), crate::front::ratelimit::client_key(ip)))
            .or_default();
        let n = if registration { &mut e.0 } else { &mut e.1 };
        if *n >= max {
            return false;
        }
        *n += 1;
        true
    }

    fn sealer(&self) -> Option<Arc<store::Sealer>> {
        let mut s = self.inner.sealer.lock().unwrap();
        if s.is_none() {
            *s = Some(Arc::new(store::Sealer::open(&self.dir).ok()?));
        }
        s.clone()
    }
}

#[cfg(unix)]
fn file_ino(m: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(m)
}

#[cfg(not(unix))]
fn file_ino(_: &std::fs::Metadata) -> u64 {
    0
}

/// The engine key an OAuth access token stands for: None for a token this server didn't issue, or one expired or
/// revoked, or whose grant (or engine key) has ended.
pub async fn token_to_engine_key(state: &OauthState, bearer: &str) -> Option<String> {
    let t = store::now();
    let s = state.current()?;
    let a = s.access.get(&store::hash(bearer))?;
    if a.expires <= t {
        return None;
    }
    let g = s.grants.get(&a.grant)?;
    if g.revoked.is_some() || g.key_expires <= t {
        return None;
    }
    state.sealer()?.unseal(&g.engine_key, &g.sealed)
}

/// How long an app's tokens and engine key live. Known cloud apps refresh on their own, so their refresh tokens last
/// a month (rotated at every use); anything else gets less.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lifetimes {
    pub access: u64,
    pub refresh: u64,
    pub key: u64,
}

pub fn lifetimes(app: &str, access: Option<u64>, refresh: Option<u64>) -> Lifetimes {
    const DAY: u64 = 86400;
    let base = match app {
        "claude" | "chatgpt" | "gemini" | "muse" | "perplexity" => Lifetimes {
            access: 3600,
            refresh: 30 * DAY,
            key: 90 * DAY,
        },
        _ => Lifetimes {
            access: 1800,
            refresh: 7 * DAY,
            key: 30 * DAY,
        },
    };
    let access = access.unwrap_or(base.access).clamp(60, DAY);
    let refresh = refresh.unwrap_or(base.refresh).clamp(access, 365 * DAY);
    Lifetimes {
        access,
        refresh,
        key: base.key.max(refresh * 2),
    }
}

/// The app a client is, from its name: one of the known ones, else its name as an engine key name allows.
pub fn app_of(client_name: &str) -> String {
    let l = client_name.to_lowercase();
    for (needle, app) in [
        ("claude", "claude"),
        ("chatgpt", "chatgpt"),
        ("openai", "chatgpt"),
        ("gemini", "gemini"),
        ("muse", "muse"),
        ("meta ai", "muse"),
        ("perplexity", "perplexity"),
    ] {
        if l.contains(needle) {
            return app.to_string();
        }
    }
    let k = keys::key_name(&l, 16);
    if k.is_empty() { "app".to_string() } else { k }
}
