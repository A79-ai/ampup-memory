//! The OAuth state on disk, shared by the front (`ampup-memory front`, which answers the OAuth routes and swaps tokens), `connect`
//! (which opens the pairing window and approves) and `devices` (which lists and revokes). They are separate
//! processes, so everything lives in `<dir>/oauth/`, readable by its owner alone:
//!
//! - `store.json` (0600): the pairing window, registered clients, authorization requests waiting for approval,
//!   authorization codes, grants (one per connected app) and their tokens. Tokens and codes are kept only as their
//!   SHA-256; an app's engine key only sealed (below). Written through a temporary file, under `store.lock`.
//! - `store.lock`: held while the store is read, changed and written. Never held across a call to the engine.
//! - `seal.key` (0600): 32 random bytes; the engine keys in `store.json` are sealed with it (ChaCha20-Poly1305), so
//!   `store.json` alone (a copy of that one file) doesn't hand anyone a key. A `backup` of the data directory holds
//!   both, and is 0600 for that.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use ring::aead::{self, Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::files;

pub const OAUTH_DIR: &str = "oauth";
const STORE_FILE: &str = "store.json";
const LOCK_FILE: &str = "store.lock";
const SEAL_FILE: &str = "seal.key";

/// Seconds since the epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `n` random bytes, hex.
pub fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    SystemRandom::new()
        .fill(&mut b)
        .expect("the system's random source");
    hex::encode(b)
}

/// Six random digits.
pub fn random_code6() -> String {
    let rng = SystemRandom::new();
    loop {
        let mut b = [0u8; 4];
        rng.fill(&mut b).expect("the system's random source");
        let n = u32::from_le_bytes(b);
        // Rejection sampling: no digit more likely than another.
        if n < u32::MAX - (u32::MAX % 1_000_000) {
            return format!("{:06}", n % 1_000_000);
        }
    }
}

/// How a token or code is kept: its SHA-256, hex.
pub fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// The pairing window `connect` opens: registration and authorization are answered only while one is open.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Window {
    pub id: String,
    /// The app named with `connect --app`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    pub opened: u64,
    pub expires: u64,
    /// The `connect` process: the window is closed once it is gone (only it can approve).
    pub pid: u32,
    /// Clients registered (DCR) in this window, capped.
    #[serde(default)]
    pub registrations: u32,
    /// Authorization requests made in this window, capped.
    #[serde(default)]
    pub requests: u32,
    /// Lifetimes asked for on `connect`, over the app's defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_secs: Option<u64>,
}

/// A client registered with Dynamic Client Registration (RFC 7591). Clients identified by a metadata document
/// (CIMD) are not stored: their `client_id` is the document's URL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Client {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub redirect_uris: Vec<String>,
    /// `none`, `client_secret_post` or `client_secret_basic`.
    pub auth_method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_hash: Option<String>,
    pub created: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Waiting for the code to be typed into `connect`.
    Waiting,
    /// Approved on the Mac: the browser's next poll gets the authorization code.
    Approved,
    /// Refused (wrong codes, `connect` quit, another request approved, too many waiting).
    Denied,
    /// The authorization code was handed to the browser.
    Done,
}

/// An authorization request (`/authorize`) waiting for the person to approve it on the Mac.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    pub window: String,
    pub client_id: String,
    pub client_name: String,
    pub redirect_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub code_challenge: String,
    pub scope: String,
    pub resource: String,
    pub issuer: String,
    /// The app this connects (`connect --app`, else from the client's name).
    pub app: String,
    /// The six digits the browser page shows and the person types into `connect`: no other request of its window
    /// ever has them, so a typed code names one request only.
    pub code: String,
    /// The address (an IPv4 address, an IPv6 /64) the request came from: its own older requests make room for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    pub created: u64,
    pub expires: u64,
    pub status: Status,
    /// The grant made from this request's code, once redeemed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_secs: Option<u64>,
}

/// An authorization code (by its hash), redeemed once at `/token`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Code {
    pub request: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub scope: String,
    pub resource: String,
    pub expires: u64,
    pub used: bool,
    /// Presented again while its first redemption was still making the connection: that connection is not made.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reused: bool,
}

/// One connected app on one device: its engine key (a Reader key, sealed) and its token family.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grant {
    pub app: String,
    pub client_id: String,
    pub client_name: String,
    /// The engine key's name (`oauth_<device>`).
    pub engine_key: String,
    /// The engine key's secret, sealed ([`Sealer`]).
    pub sealed: String,
    pub key_expires: u64,
    pub created: u64,
    pub access_secs: u64,
    pub refresh_secs: u64,
    pub scope: String,
    pub resource: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<u64>,
    /// Why it no longer works, where it doesn't (tokens are gone; the engine key revoked or listed here as left).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Access {
    pub grant: String,
    pub expires: u64,
}

/// A refresh token (by its hash). A used one is kept until it would have expired, so presenting it again is seen as
/// reuse, which revokes the whole family.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Refresh {
    pub grant: String,
    pub client_id: String,
    pub expires: u64,
    pub used: bool,
}

/// A laptop's writer key (`devices add --laptop`): only its name and expiry; the key itself is printed once.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Laptop {
    pub engine_key: String,
    pub created: u64,
    pub expires: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<Window>,
    #[serde(default)]
    pub clients: BTreeMap<String, Client>,
    #[serde(default)]
    pub pending: BTreeMap<String, Pending>,
    #[serde(default)]
    pub codes: BTreeMap<String, Code>,
    /// By device name.
    #[serde(default)]
    pub grants: BTreeMap<String, Grant>,
    #[serde(default)]
    pub access: BTreeMap<String, Access>,
    #[serde(default)]
    pub refresh: BTreeMap<String, Refresh>,
    /// By the name given to `devices add --laptop`.
    #[serde(default)]
    pub laptops: BTreeMap<String, Laptop>,
}

impl Store {
    /// The open window, where one is open and its `connect` still runs.
    pub fn open_window(&self, t: u64) -> Option<&Window> {
        self.window
            .as_ref()
            .filter(|w| w.expires > t && connect_alive(w.pid))
    }

    /// Drops what has expired: tokens, codes, finished requests, long-revoked grants, unused registrations.
    pub fn prune(&mut self, t: u64) {
        self.access.retain(|_, a| a.expires > t);
        self.refresh.retain(|_, r| r.expires > t);
        self.codes.retain(|_, c| c.expires + 3600 > t);
        self.pending.retain(|_, p| p.expires + 3600 > t);
        self.grants.retain(|_, g| {
            g.revoked.is_none() || g.last_refresh.unwrap_or(g.created) + 30 * 86400 > t
        });
        if self.window.as_ref().is_some_and(|w| w.expires <= t) {
            self.window = None;
        }
        // A client registered over a day ago that never got a grant and has no request in flight.
        let used: std::collections::HashSet<&str> = self
            .grants
            .values()
            .map(|g| g.client_id.as_str())
            .chain(self.pending.values().map(|p| p.client_id.as_str()))
            .collect();
        let keep: Vec<String> = self
            .clients
            .iter()
            .filter(|(id, c)| used.contains(id.as_str()) || c.created + 86400 > t)
            .map(|(id, _)| id.clone())
            .collect();
        self.clients.retain(|id, _| keep.contains(id));
    }

    /// Ends a grant's token family: its access and refresh tokens are gone at once. The engine key is the caller's
    /// to revoke (outside the lock).
    pub fn end_family(&mut self, grant: &str, why: &str) {
        self.access.retain(|_, a| a.grant != grant);
        self.refresh.retain(|_, r| r.grant != grant);
        if let Some(g) = self.grants.get_mut(grant)
            && g.revoked.is_none()
        {
            g.revoked = Some(why.to_string());
        }
    }
}

/// Whether the `connect` process `pid` still runs.
fn connect_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    crate::engine::command_of(pid).is_some_and(|c| c.contains("connect"))
}

pub fn oauth_dir(dir: &Path) -> Result<PathBuf> {
    let d = dir.join(OAUTH_DIR);
    if !d.exists() {
        std::fs::create_dir_all(&d).with_context(|| format!("create {}", d.display()))?;
    }
    files::set_mode(&d, 0o700)?;
    Ok(d)
}

pub fn store_path(dir: &Path) -> PathBuf {
    dir.join(OAUTH_DIR).join(STORE_FILE)
}

/// The store as it is on disk, without the lock (it is replaced whole, by rename, so a read sees one version).
pub fn read(dir: &Path) -> Result<Store> {
    let p = store_path(dir);
    match std::fs::read(&p) {
        Ok(b) => {
            serde_json::from_slice(&b).with_context(|| format!("{} isn't readable", p.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
        Err(e) => Err(e).with_context(|| format!("{}", p.display())),
    }
}

/// Runs `f` on the store under its lock, and writes it back when `f` changed it. `f` must not call the engine.
pub fn change<T>(dir: &Path, f: impl FnOnce(&mut Store) -> T) -> Result<T> {
    let d = oauth_dir(dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(d.join(LOCK_FILE))
        .with_context(|| format!("{}", d.join(LOCK_FILE).display()))?;
    lock.lock().context("lock the OAuth store")?;
    let mut s = read(dir)?;
    let before = serde_json::to_vec(&s)?;
    s.prune(now());
    let out = f(&mut s);
    s.version = 1;
    let after = serde_json::to_vec_pretty(&s)?;
    if serde_json::to_vec(&s)? != before {
        files::write_private(&store_path(dir), &after)?;
    }
    drop(lock);
    Ok(out)
}

/// Seals and opens the engine keys kept in the store, with `<dir>/oauth/seal.key`.
pub struct Sealer(LessSafeKey);

impl Sealer {
    /// The data directory's sealing key, made (0600) on first use.
    pub fn open(dir: &Path) -> Result<Sealer> {
        let d = oauth_dir(dir)?;
        let p = d.join(SEAL_FILE);
        let bytes = match std::fs::read(&p) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Made under the store's lock, so two processes don't each make one.
                change(dir, |_| -> Result<Vec<u8>> {
                    if let Ok(b) = std::fs::read(&p) {
                        return Ok(b);
                    }
                    let mut b = vec![0u8; 32];
                    SystemRandom::new()
                        .fill(&mut b)
                        .map_err(|_| anyhow!("the system's random source"))?;
                    files::write_private(&p, &b)?;
                    Ok(b)
                })??
            }
            Err(e) => return Err(e).with_context(|| format!("{}", p.display())),
        };
        if bytes.len() != 32 {
            bail!("{} isn't a sealing key (32 bytes)", p.display());
        }
        let key =
            UnboundKey::new(&CHACHA20_POLY1305, &bytes).map_err(|_| anyhow!("sealing key"))?;
        Ok(Sealer(LessSafeKey::new(key)))
    }

    /// `secret` sealed, bound to `name` (the engine key's name): hex of nonce and ciphertext.
    pub fn seal(&self, name: &str, secret: &str) -> Result<String> {
        let mut nonce = [0u8; aead::NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow!("the system's random source"))?;
        let mut buf = secret.as_bytes().to_vec();
        self.0
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(name.as_bytes()),
                &mut buf,
            )
            .map_err(|_| anyhow!("seal"))?;
        let mut out = nonce.to_vec();
        out.extend(buf);
        Ok(hex::encode(out))
    }

    pub fn unseal(&self, name: &str, sealed: &str) -> Option<String> {
        let raw = hex::decode(sealed).ok()?;
        if raw.len() < aead::NONCE_LEN {
            return None;
        }
        let (n, c) = raw.split_at(aead::NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(n).ok()?;
        let mut buf = c.to_vec();
        let plain = self
            .0
            .open_in_place(nonce, Aad::from(name.as_bytes()), &mut buf)
            .ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }
}
