//! The front: the always-on process (`ampup-memory front`) that is a personal memory's public door.
//!
//! It terminates TLS (a certificate from ACME, or from the built-in local CA), answers `/healthz` and the OAuth
//! routes itself, and forwards everything else to the engine's keyed port on 127.0.0.1, with the caller's bearer
//! swapped for the engine key it stands for. It never forwards to the engine's local port, which grants this
//! machine's admin. The engine has no rate limits, body limits or timeouts of its own for callers from outside:
//! the front is the only guard. It runs as its own process (never inside `serve`), and only on a data directory
//! set up for personal mode.
//!
//! Its files, in the data directory:
//! - `front.json`: its settings (below): the keyed port (written by personal mode's setup), what `front`'s flags
//!   say, and the browser origins the engine lets in.
//! - `front.lock`: held by the running front, holding its pid.
//! - `front/ca/`: the local CA (`ca init`): `root.pem` and `root.key` (0600).
//! - `front/local/`: the leaf the local CA issued (`leaf.pem`, `leaf.key` 0600).
//! - `front/acme/`: the ACME account (`account.json`, 0600), the certificate (`cert.pem`, `key.pem` 0600) and what
//!   happened last (`state.json`: when it was issued, when it renews, the last error).
//! - `held/notified.json`: the flagged held writes already told of ([`crate::held`]), beside the engine's queue.

pub mod acme;
pub mod ca;
pub mod listen;
pub mod proxy;
pub mod ratelimit;
pub mod tailscale;

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::files;

pub const FRONT_FILE: &str = "front.json";
pub const FRONT_LOCK: &str = "front.lock";
pub const FRONT_DIR: &str = "front";
/// The default public address: every interface, the HTTPS port. macOS lets a user bind ports under 1024 on
/// 0.0.0.0 without root.
pub const DEFAULT_LISTEN: &str = "0.0.0.0:443";
pub const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";
/// The launchd label `front --install` writes (the same as before the front moved into the engine binary, so
/// installing it again replaces that agent rather than adding a second).
pub const LAUNCHD_LABEL: &str = "ai.ampup.memory.personal-front";

/// `front.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FrontConfig {
    #[serde(default = "one")]
    pub version: u32,
    /// The engine's keyed port on 127.0.0.1 (`serve --keyed-port`): where the front forwards. Personal mode's setup
    /// sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyed_port: Option<u16>,
    /// Where the front listens [default: 0.0.0.0:443].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    /// Where its certificate comes from [default: the local CA].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsMode>,
    /// The local CA's leaf is for `<name>.local` [default: this machine's local host name].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acme: Option<AcmeConfig>,
    /// Tailscale Serve or Funnel in front of a plain-HTTP listener on 127.0.0.1 (`front --tailscale`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<tailscale::Config>,
    #[serde(default)]
    pub limits: Limits,
    /// The browser origins (an extension's `chrome-extension://<id>` or `moz-extension://<uuid>`, or an https
    /// origin) the engine lets reach its keyed port: passed as AMPUP_MEMORY_ALLOWED_ORIGINS wherever the engine is
    /// started from here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_origins: Vec<String>,
    /// Fields this program doesn't know, kept when it rewrites the file.
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum TlsMode {
    /// A leaf from the built-in local CA (`ca init`), for <name>.local and this machine's LAN addresses.
    LocalCa,
    /// A certificate from an ACME CA (Let's Encrypt) for a domain name or a public IP address.
    Acme,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum Challenge {
    /// TLS-ALPN-01: answered on the front's own TLS port (which the CA reaches on 443).
    #[serde(rename = "tls-alpn-01")]
    #[value(name = "tls-alpn-01")]
    TlsAlpn01,
    /// HTTP-01: answered on a plain HTTP listener (which the CA reaches on 80).
    #[serde(rename = "http-01")]
    #[value(name = "http-01")]
    Http01,
}

impl Challenge {
    pub fn name(self) -> &'static str {
        match self {
            Challenge::TlsAlpn01 => "tls-alpn-01",
            Challenge::Http01 => "http-01",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AcmeConfig {
    /// The domain name, or the public IP address, the certificate is for.
    pub identifier: String,
    /// The ACME directory [default: Let's Encrypt].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    /// A contact address for the CA (`mailto:` added where missing). Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact: Option<String>,
    /// The challenges to try, in order [default: tls-alpn-01, then http-01].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub challenges: Vec<Challenge>,
    /// Where the HTTP-01 listener binds [default: 0.0.0.0:80]. It also redirects plain HTTP to HTTPS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_listen: Option<String>,
    /// The CA's certificate profile [default: `shortlived` for an IP address (Let's Encrypt issues IP certificates
    /// only so, about 160 h), the CA's default for a name].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Renew once this fraction of a certificate's lifetime has passed [default: 1/2 for one shorter than 10 days,
    /// 2/3 otherwise].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renew_after: Option<f64>,
    /// A PEM root to trust for the ACME directory's own HTTPS (a test CA such as Pebble). Never needed for Let's
    /// Encrypt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory_root: Option<PathBuf>,
}

impl AcmeConfig {
    pub fn directory(&self) -> &str {
        self.directory.as_deref().unwrap_or(LETS_ENCRYPT)
    }

    pub fn ip(&self) -> Option<IpAddr> {
        self.identifier.parse().ok()
    }

    pub fn challenges(&self) -> Vec<Challenge> {
        if self.challenges.is_empty() {
            vec![Challenge::TlsAlpn01, Challenge::Http01]
        } else {
            self.challenges.clone()
        }
    }

    pub fn http_listen(&self) -> &str {
        self.http_listen.as_deref().unwrap_or("0.0.0.0:80")
    }

    pub fn profile(&self) -> Option<&str> {
        match &self.profile {
            Some(p) if p.is_empty() || p == "default" => None,
            Some(p) => Some(p),
            None if self.ip().is_some() => Some("shortlived"),
            None => None,
        }
    }

    /// The fraction of a lifetime of `lifetime` after which it renews.
    pub fn renew_fraction(&self, lifetime: Duration) -> f64 {
        match self.renew_after {
            Some(f) if f > 0.0 && f < 1.0 => f,
            _ if lifetime < Duration::from_secs(10 * 86_400) => 0.5,
            _ => 2.0 / 3.0,
        }
    }
}

/// The most a request's head (request line and headers) may take, on HTTP/1.1 and HTTP/2 alike: a bigger one gets
/// 431. Real clients send a few KB; hyper alone allowed ~400 KB on HTTP/1.1.
pub const MAX_HEADER_BYTES: usize = 32 * 1024;

/// `Strict-Transport-Security` on every response over TLS. A day: long enough to keep a browser (the pairing page)
/// from being downgraded between visits, short enough that moving the name (ACME to the local CA, or back) costs
/// little. Never `includeSubDomains`: an IP address has none, and an ACME domain's other names aren't this server's.
pub const HSTS: &str = "max-age=86400";

/// The guards the front puts in front of the engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// Requests per minute from one IP address (all routes), with bursts of a sixth of it.
    pub per_ip_per_minute: u32,
    /// Requests per minute with one bearer.
    pub per_token_per_minute: u32,
    /// Refused credentials (401) per minute from one IP address before it is refused unread (429).
    pub failed_auth_per_minute: u32,
    /// The largest request body, in bytes.
    pub max_body_bytes: u64,
    /// How long the engine may take to start answering (its response headers); a stream (SSE) then runs on.
    pub response_timeout_secs: u64,
    /// How long a client may take to send its request headers, and its TLS handshake.
    pub header_timeout_secs: u64,
    /// How long a client may take to send a request's whole body, from when its headers arrived.
    pub body_timeout_secs: u64,
    /// An HTTP/2 connection that starts no request for this long is closed (gracefully: what it has under way
    /// finishes). HTTP/1.1 waits `header_timeout_secs` between requests.
    pub idle_timeout_secs: u64,
    /// Connections open at once.
    pub max_connections: usize,
    /// Connections open at once from one IP address, so no one client holds every slot.
    pub max_connections_per_ip: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            per_ip_per_minute: 600,
            per_token_per_minute: 600,
            failed_auth_per_minute: 30,
            max_body_bytes: 8 << 20,
            response_timeout_secs: 300,
            header_timeout_secs: 15,
            body_timeout_secs: 60,
            idle_timeout_secs: 60,
            max_connections: 512,
            max_connections_per_ip: 32,
        }
    }
}

impl FrontConfig {
    pub fn listen(&self) -> &str {
        self.listen.as_deref().unwrap_or(DEFAULT_LISTEN)
    }

    pub fn tls(&self) -> TlsMode {
        self.tls.unwrap_or(TlsMode::LocalCa)
    }

    /// Whether the TLS listener (`listen`) has a certificate source: ACME, or a local CA that exists. With
    /// Tailscale on and neither, the front serves the Tailscale listener alone.
    pub fn tls_ready(&self, dir: &Path) -> bool {
        self.tls() == TlsMode::Acme || ca::exists(dir)
    }
}

pub fn config_path(dir: &Path) -> PathBuf {
    dir.join(FRONT_FILE)
}

/// `front.json`, or the defaults where there is none.
pub fn load(dir: &Path) -> Result<FrontConfig> {
    let p = config_path(dir);
    match std::fs::read_to_string(&p) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("{} isn't readable", p.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FrontConfig {
            version: 1,
            ..Default::default()
        }),
        Err(e) => Err(e).with_context(|| format!("{}", p.display())),
    }
}

pub fn save(dir: &Path, c: &FrontConfig) -> Result<()> {
    files::write_json(&config_path(dir), &serde_json::to_value(c)?)
}

/// The engine's keyed port for `dir`: front.json's, else the engine's port plus one.
pub fn keyed_port(dir: &Path, engine_port: u16) -> u16 {
    load(dir)
        .ok()
        .and_then(|c| c.keyed_port)
        .unwrap_or_else(|| engine_port.wrapping_add(1).max(1))
}

/// A directory under the data directory, readable by its owner alone.
pub fn private_dir(dir: &Path, sub: &str) -> Result<PathBuf> {
    let d = dir.join(FRONT_DIR).join(sub);
    std::fs::create_dir_all(&d).with_context(|| format!("create {}", d.display()))?;
    files::set_mode(&dir.join(FRONT_DIR), 0o700)?;
    files::set_mode(&d, 0o700)?;
    Ok(d)
}

/// What `front`'s flags ask to change in front.json.
#[derive(Debug, Default, clap::Args)]
pub struct ServeFlags {
    /// The data directory [default: ~/.ampup-memory]
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Where to listen, ADDR:PORT [default: front.json's, else 0.0.0.0:443]
    #[arg(long)]
    pub listen: Option<String>,
    /// Where the certificate comes from [default: front.json's, else local-ca]
    #[arg(long, value_enum)]
    pub tls: Option<TlsMode>,
    /// local-ca: the leaf is for <NAME>.local [default: this machine's local host name]
    #[arg(long)]
    pub name: Option<String>,
    /// acme: the domain name or public IP address the certificate is for (sets --tls acme)
    #[arg(long, value_name = "NAME_OR_IP")]
    pub acme: Option<String>,
    /// acme: the ACME directory URL [default: Let's Encrypt]
    #[arg(long)]
    pub acme_directory: Option<String>,
    /// acme: a contact email for the CA
    #[arg(long)]
    pub acme_contact: Option<String>,
    /// acme: the challenge(s) to try, in order [default: tls-alpn-01,http-01]
    #[arg(long, value_enum, value_delimiter = ',')]
    pub acme_challenge: Vec<Challenge>,
    /// acme: where the HTTP-01 listener binds [default: 0.0.0.0:80]
    #[arg(long)]
    pub acme_http_listen: Option<String>,
    /// acme: the CA's certificate profile [default: shortlived for an IP address; `default` for the CA's own]
    #[arg(long)]
    pub acme_profile: Option<String>,
    /// acme: renew once this fraction of the lifetime has passed [default: 1/2 under 10 days, else 2/3]
    #[arg(long)]
    pub acme_renew_after: Option<f64>,
    /// acme: a PEM root to trust for the ACME directory itself (a test CA such as Pebble)
    #[arg(long)]
    pub acme_directory_root: Option<PathBuf>,
    /// Tailscale: `funnel` (public: https://<mac>.<tailnet>.ts.net for cloud apps), `serve` (your tailnet only), or
    /// `off` (removes the mapping this program set, nothing else). tailscaled ends TLS on this Mac and proxies to a
    /// plain-HTTP listener on 127.0.0.1
    #[arg(long, value_enum, value_name = "MODE")]
    pub tailscale: Option<tailscale::Mode>,
    /// tailscale: the port of that listener on 127.0.0.1 [default: front.json's, else 8444]
    #[arg(long, value_name = "PORT")]
    pub tailscale_port: Option<u16>,
    /// Write the launchd agent (~/Library/LaunchAgents/ai.ampup.memory.personal-front.plist) that keeps
    /// `front` running, and say how to load it; nothing is served or loaded
    #[arg(long)]
    pub install: bool,
}

impl ServeFlags {
    fn any_setting(&self) -> bool {
        self.listen.is_some()
            || self.tls.is_some()
            || self.name.is_some()
            || self.acme.is_some()
            || self.acme_directory.is_some()
            || self.acme_contact.is_some()
            || !self.acme_challenge.is_empty()
            || self.acme_http_listen.is_some()
            || self.acme_profile.is_some()
            || self.acme_renew_after.is_some()
            || self.acme_directory_root.is_some()
            || self.tailscale.is_some()
            || self.tailscale_port.is_some()
    }

    /// `c` with these flags applied.
    fn apply(&self, c: &mut FrontConfig) -> Result<()> {
        if let Some(l) = &self.listen {
            l.parse::<SocketAddr>()
                .map_err(|_| anyhow!("--listen {l}: give ADDR:PORT, e.g. 0.0.0.0:443"))?;
            c.listen = Some(l.clone());
        }
        if let Some(n) = &self.name {
            c.name = Some(ca::clean_name(n)?);
        }
        let acme_flag = self.acme.is_some()
            || self.acme_directory.is_some()
            || self.acme_contact.is_some()
            || !self.acme_challenge.is_empty()
            || self.acme_http_listen.is_some()
            || self.acme_profile.is_some()
            || self.acme_renew_after.is_some()
            || self.acme_directory_root.is_some();
        if acme_flag {
            let mut a = c.acme.clone().unwrap_or_default();
            if let Some(i) = &self.acme {
                a.identifier = i.trim().trim_end_matches('.').to_ascii_lowercase();
            }
            if a.identifier.is_empty() {
                bail!(
                    "--acme NAME_OR_IP: the domain name or public IP address the certificate is for"
                );
            }
            if let Some(d) = &self.acme_directory {
                a.directory = Some(d.clone());
            }
            if let Some(m) = &self.acme_contact {
                a.contact = Some(m.clone());
            }
            if !self.acme_challenge.is_empty() {
                a.challenges = self.acme_challenge.clone();
            }
            if let Some(h) = &self.acme_http_listen {
                h.parse::<SocketAddr>().map_err(|_| {
                    anyhow!("--acme-http-listen {h}: give ADDR:PORT, e.g. 0.0.0.0:80")
                })?;
                a.http_listen = Some(h.clone());
            }
            if let Some(p) = &self.acme_profile {
                a.profile = Some(p.clone());
            }
            if let Some(f) = self.acme_renew_after {
                if !(f > 0.0 && f < 1.0) {
                    bail!("--acme-renew-after is a fraction between 0 and 1");
                }
                a.renew_after = Some(f);
            }
            if let Some(r) = &self.acme_directory_root {
                a.directory_root = Some(files::canonical(r)?);
            }
            c.acme = Some(a);
            if self.tls.is_none() {
                c.tls = Some(TlsMode::Acme);
            }
        }
        if let Some(t) = self.tls {
            c.tls = Some(t);
        }
        if c.tls() == TlsMode::Acme && c.acme.as_ref().is_none_or(|a| a.identifier.is_empty()) {
            bail!(
                "--tls acme needs --acme NAME_OR_IP: the domain name or public IP address to certify"
            );
        }
        Ok(())
    }
}

/// `front`: saves what its flags say in front.json (setting or removing the Tailscale mapping first), then runs
/// the front (or, with `--install`, writes its launchd agent).
pub fn serve(flags: ServeFlags) -> Result<()> {
    let (dir, engine_port) = files::setup(flags.dir.as_deref())?;
    let mut c = load(&dir)?;
    if flags.any_setting() {
        flags.apply(&mut c)?;
        apply_tailscale(&flags, &dir, &mut c, engine_port)?;
        save(&dir, &c)?;
        println!("saved in {}", config_path(&dir).display());
    }
    if flags.install {
        return install(&dir);
    }
    if flags.any_setting()
        && let Some(pid) = running(&dir)
    {
        println!(
            "The front already runs (pid {pid}); it uses these settings once restarted: \
             `launchctl kickstart -k gui/$(id -u)/{LAUNCHD_LABEL}` (the launchd agent), or stop it and run \
             `ampup-memory front`."
        );
        return Ok(());
    }
    if c.tailscale.is_none() && c.tls() == TlsMode::LocalCa && !ca::exists(&dir) {
        bail!(
            "no local CA in {}: create it with `ampup-memory ca init`, use a public certificate with \
             `front --acme <domain or IP>`, or a Tailscale name with `front --tailscale funnel`",
            dir.display()
        );
    }
    let keyed = c.keyed_port.ok_or_else(|| {
        anyhow!(
            "front.json names no keyed port for the engine: set personal mode up (`ampup-memory personal init` \
             starts the engine with one and saves it there)"
        )
    })?;
    if keyed == engine_port {
        bail!(
            "the keyed port is the engine's local port ({engine_port}): the front never forwards there"
        );
    }
    let _lock = take_lock(&dir)?;
    // The front keeps the engine serving: started when it isn't (after a reboot), again when it stops.
    crate::supervise::spawn(dir.clone());
    // Each held write the engine's check flagged is told of once.
    crate::held::spawn(dir.clone(), engine_port);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("start the runtime")?;
    runtime.block_on(run(dir, c, keyed, engine_port))
}

/// `--tailscale` and `--tailscale-port`: sets the mapping (after the preflight) or removes this program's, and
/// writes what it did into `c`. Nothing in `c` changes when it fails.
fn apply_tailscale(
    flags: &ServeFlags,
    dir: &Path,
    c: &mut FrontConfig,
    engine_port: u16,
) -> Result<()> {
    use tailscale::{Mode, Removed};
    let mode = match (flags.tailscale, &c.tailscale) {
        (Some(m), _) => m,
        (None, Some(t)) if flags.tailscale_port.is_some() => t.mode,
        (None, None) if flags.tailscale_port.is_some() => {
            bail!("--tailscale-port goes with --tailscale funnel|serve")
        }
        (None, _) => return Ok(()),
    };
    if mode == Mode::Off {
        let Some(t) = c.tailscale.clone() else {
            println!("Tailscale isn't on in front.json: nothing to remove");
            return Ok(());
        };
        if tailscale::find_cli().is_none() {
            println!("Tailscale isn't installed here: no mapping to remove");
        } else {
            match tailscale::remove(t.port()) {
                Ok(Removed::Done) => println!(
                    "Tailscale: removed this program's mapping (/ on port {} -> {})",
                    tailscale::HTTPS_PORT,
                    t.target()
                ),
                Ok(Removed::NothingOurs) => {
                    println!("Tailscale serves nothing of this program's: nothing to remove")
                }
                Ok(Removed::LeftTheirs(w)) => {
                    println!("Tailscale: {w}, which isn't this program's: left as it is")
                }
                Err(p) => bail!("couldn't remove the Tailscale mapping: {p}"),
            }
        }
        c.tailscale = None;
        return Ok(());
    }
    let old = c.tailscale.clone();
    let mut t = old.clone().unwrap_or(tailscale::Config {
        mode,
        port: None,
        name: None,
    });
    t.mode = mode;
    if let Some(p) = flags.tailscale_port {
        t.port = Some(p);
    }
    let port = t.port();
    let keyed = c.keyed_port.unwrap_or(0);
    if port == 0 || port == engine_port || port == keyed {
        bail!(
            "--tailscale-port {port}: give a free port, not the engine's ({engine_port}) or its keyed port ({keyed})"
        );
    }
    let front = running(dir);
    if let Some(pid) = crate::engine::listener(port)
        && Some(pid) != front
    {
        bail!(
            "127.0.0.1:{port} is held by another program ({}): pick another with --tailscale-port",
            crate::engine::who(Some(pid))
        );
    }
    // Moving to another port: the old mapping (to the old port) goes first, or it would look like someone else's.
    if let Some(o) = &old
        && o.port() != port
        && let Err(p) = tailscale::remove(o.port())
    {
        bail!("couldn't remove the Tailscale mapping to the old port: {p}");
    }
    let name = tailscale::ensure(mode, port)
        .map_err(|p| anyhow!("Tailscale isn't ready for `{}`: {p}", mode.name()))?;
    println!(
        "Tailscale {}: https://{name} -> {} ({})",
        mode.name(),
        t.target(),
        if mode == Mode::Funnel {
            "public, through Tailscale Funnel"
        } else {
            "your tailnet only"
        }
    );
    t.name = Some(name);
    c.tailscale = Some(t);
    Ok(())
}

/// Holds `front.lock` (with this pid in it) while the front runs: one front per data directory.
fn take_lock(dir: &Path) -> Result<std::fs::File> {
    use std::io::{Seek, Write};
    let p = dir.join(FRONT_LOCK);
    let Some(mut f) = crate::engine::try_take(&p)? else {
        let pid = std::fs::read_to_string(&p).unwrap_or_default();
        bail!(
            "the front already runs on {} (pid {}): stop it first",
            dir.display(),
            pid.trim()
        );
    };
    f.set_len(0)?;
    f.rewind()?;
    write!(f, "{}", std::process::id())?;
    f.flush()?;
    Ok(f)
}

/// The pid of the front running on `dir`, where one holds `front.lock`.
pub fn running(dir: &Path) -> Option<u32> {
    let p = dir.join(FRONT_LOCK);
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&p)
        .ok()?;
    match f.try_lock() {
        Ok(()) => None,
        Err(std::fs::TryLockError::WouldBlock) => Some(
            std::fs::read_to_string(&p)
                .ok()?
                .trim()
                .parse()
                .unwrap_or(0),
        ),
        Err(_) => None,
    }
}

async fn run(dir: PathBuf, c: FrontConfig, keyed: u16, engine_port: u16) -> Result<()> {
    // One crypto provider for every TLS connection this process makes (its listener, ACME, client metadata
    // documents): ring. The engine's dependencies build aws-lc-rs as well, and with two providers built and none
    // installed, rustls panics at the first connection that doesn't name one.
    // ring has no post-quantum key exchange (rustls 0.23.49 deprecates its default_provider for that); moving to
    // aws-lc-rs changes every TLS connection the front makes, so it is a change of its own.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listen: SocketAddr = c
        .listen()
        .parse()
        .map_err(|_| anyhow!("front.json listen {}: give ADDR:PORT", c.listen()))?;
    let oauth = crate::oauth::OauthState::new(dir.clone(), engine_port);
    let ingress = c
        .tailscale
        .as_ref()
        .map(|t| Arc::new(proxy::Ingress::new(t.name.clone(), &c.limits)));
    let app = proxy::App::new(keyed, c.limits.clone(), oauth.clone(), ingress.clone());
    // tailscaled's listener: plain HTTP on loopback only (tailscaled ends TLS and proxies here).
    let plain = match (&c.tailscale, &ingress) {
        (Some(t), Some(ingress)) => {
            let at = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, t.port()));
            let l = tokio::net::TcpListener::bind(at)
                .await
                .with_context(|| format!("listen on {at} (for Tailscale)"))?;
            eprintln!(
                "ampup-memory front: Tailscale {} on {at} for https://{}, forwarding to the engine's keyed \
                 port 127.0.0.1:{keyed}",
                t.mode.name(),
                t.name.as_deref().unwrap_or("<name not known yet>")
            );
            tokio::spawn(keep_tailscale(dir.clone(), t.clone(), ingress.clone()));
            Some(l)
        }
        _ => None,
    };
    let tls_listener = if c.tls_ready(&dir) || c.tailscale.is_none() {
        let certs = Arc::new(listen::Certs::default());
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .with_context(|| format!("listen on {listen}"))?;
        eprintln!(
            "ampup-memory front: https on {listen}, forwarding to the engine's keyed port \
             127.0.0.1:{keyed} ({} certificate)",
            match c.tls() {
                TlsMode::LocalCa => "local CA",
                TlsMode::Acme => "ACME",
            }
        );
        start_certs(&dir, &c, listen, &certs).await?;
        Some((listener, certs))
    } else {
        eprintln!(
            "ampup-memory front: no local CA and no ACME certificate set up, so no listener on {listen}: \
             Tailscale only"
        );
        None
    };
    match (tls_listener, plain) {
        (Some((l, certs)), Some(p)) => {
            tokio::try_join!(
                listen::serve(l, certs, app.clone(), &c.limits),
                listen::serve_plain(p, app, &c.limits)
            )?;
            Ok(())
        }
        (Some((l, certs)), None) => listen::serve(l, certs, app, &c.limits).await,
        (None, Some(p)) => listen::serve_plain(p, app, &c.limits).await,
        (None, None) => bail!("nothing to listen on"),
    }
}

/// The TLS listener's certificate: the local CA's leaf (kept current), or ACME's (ordered and renewed).
async fn start_certs(
    dir: &Path,
    c: &FrontConfig,
    listen: SocketAddr,
    certs: &Arc<listen::Certs>,
) -> Result<()> {
    match c.tls() {
        TlsMode::LocalCa => {
            let name = c.name.clone().unwrap_or_else(ca::local_name);
            ca::keep_leaf(dir, &name, certs)?;
            let (dir, certs) = (dir.to_path_buf(), certs.clone());
            tokio::spawn(async move {
                // The LAN addresses change (DHCP, another network): the leaf follows, checked every 5 minutes.
                loop {
                    tokio::time::sleep(Duration::from_secs(300)).await;
                    if let Err(e) = ca::keep_leaf(&dir, &name, &certs) {
                        eprintln!("local CA: couldn't renew the leaf: {e:#}");
                    }
                }
            });
        }
        TlsMode::Acme => {
            let a = c
                .acme
                .clone()
                .ok_or_else(|| anyhow!("front.json: tls acme without acme"))?;
            let tokens = acme::Http01Tokens::default();
            let http = if a.challenges().contains(&Challenge::Http01) {
                match acme::http_listener(&a, tokens.clone(), listen.port()).await {
                    Ok(()) => true,
                    Err(e) => {
                        eprintln!(
                            "acme: no HTTP-01 listener ({e:#}); only TLS-ALPN-01 can be answered"
                        );
                        false
                    }
                }
            } else {
                false
            };
            acme::load_saved(dir, &a, certs);
            let (dir, certs) = (dir.to_path_buf(), certs.clone());
            tokio::spawn(acme::keep(dir, a, certs, tokens, http));
        }
    }
    Ok(())
}

/// Keeps the Tailscale side right while the front runs, every minute: the machine's name (which the listener
/// checks `Host` against, and front.json remembers), and the mapping. At start (Tailscale may come up after the
/// front, at login) and when the name changes, it sets the mapping where it isn't so; once it was there, a mapping
/// that went away (removed by hand) is only reported, not put back.
async fn keep_tailscale(dir: PathBuf, t: tailscale::Config, ingress: Arc<proxy::Ingress>) {
    let mut confirmed = false;
    let mut said = String::new();
    let mut say = |s: String| {
        if s != said {
            eprintln!(
                "{} tailscale: {s}",
                humantime::format_rfc3339_seconds(std::time::SystemTime::now())
            );
            said = s;
        }
    };
    loop {
        let (mode, port, known) = (t.mode, t.port(), ingress.name());
        let r = tokio::task::spawn_blocking(move || {
            let (cli, node) = tailscale::node()?;
            if node.name.is_empty() {
                return Err(tailscale::Problem {
                    why: "Tailscale doesn't say this machine's name".into(),
                    fix: "enable MagicDNS".into(),
                });
            }
            let renamed = known.as_deref() != Some(node.name.as_str());
            if !confirmed || renamed {
                tailscale::ensure(mode, port).map(|n| (n, true, None))
            } else {
                let m = tailscale::serve_config(&cli)
                    .map(|sc| tailscale::mapping(&sc, &node.name, port))
                    .ok();
                Ok((node.name, false, m))
            }
        })
        .await;
        match r {
            Ok(Ok((name, set, m))) => {
                if ingress.name().as_deref() != Some(name.as_str()) {
                    ingress.set_name(&name);
                    if let Ok(mut c) = load(&dir)
                        && let Some(ct) = c.tailscale.as_mut()
                    {
                        ct.name = Some(name.clone());
                        let _ = save(&dir, &c);
                    }
                }
                if set {
                    confirmed = true;
                    say(format!(
                        "https://{name} -> {} ({})",
                        t.target(),
                        if mode == tailscale::Mode::Funnel {
                            "Funnel: public"
                        } else {
                            "serve: tailnet only"
                        }
                    ));
                } else {
                    match m {
                        Some(tailscale::Mapping::Ours { funnel })
                            if funnel == (mode == tailscale::Mode::Funnel) =>
                        {
                            say(format!("https://{name} -> {} (live)", t.target()))
                        }
                        Some(other) => say(format!(
                            "the mapping for https://{name} isn't this front's any more ({other:?}): \
                             `ampup-memory front --tailscale {}` sets it again",
                            mode.name()
                        )),
                        None => {}
                    }
                }
            }
            Ok(Err(p)) => say(format!("{} (fix: {})", p.why, p.fix)),
            Err(e) => say(format!("check failed: {}", crate::stopped(&e))),
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// Writes the launchd agent that keeps `front` running, and says how to load it. Never runs launchctl.
fn install(dir: &Path) -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!(
            "--install writes a launchd agent (macOS); elsewhere run `ampup-memory front --dir {}` from your \
             service manager",
            dir.display()
        );
    }
    let exe = std::env::current_exe()
        .and_then(|e| e.canonicalize())
        .context("where this program is")?;
    let agents = files::home()?.join("Library/LaunchAgents");
    std::fs::create_dir_all(&agents).with_context(|| format!("create {}", agents.display()))?;
    let logs = dir.join("logs");
    std::fs::create_dir_all(&logs).with_context(|| format!("create {}", logs.display()))?;
    let plist = agents.join(format!("{LAUNCHD_LABEL}.plist"));
    // launchd gives an agent a short PATH; the engine started from it gets this one, so a model's CLI (Claude Code,
    // Codex) and what it runs are found as they are here.
    let env = launchd_env();
    std::fs::write(&plist, plist_text(&exe, dir, &env))
        .with_context(|| format!("write {}", plist.display()))?;
    println!("wrote {}", plist.display());
    println!(
        "It runs `{} front --dir {}` at login and keeps it running. The front keeps the engine serving: it starts \
         it when it isn't (after a reboot) and again when it stops, in a clean environment with the keyed port, \
         unless the engine's own service serves the directory.",
        exe.display(),
        dir.display()
    );
    for (k, v) in &env {
        println!("  {k}={v}");
    }
    println!(
        "Load it:    launchctl bootstrap gui/$(id -u) {}",
        plist.display()
    );
    println!("Unload it:  launchctl bootout gui/$(id -u)/{LAUNCHD_LABEL}");
    println!("Its log:    {}", logs.join("front.log").display());
    Ok(())
}

/// What the agent's environment carries besides what launchd sets (HOME): this shell's PATH, so a model's CLI is
/// found as it is here. Never a key.
fn launchd_env() -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(p) = std::env::var_os("PATH").filter(|p| !p.is_empty()) {
        env.push(("PATH".to_string(), p.to_string_lossy().into_owned()));
    }
    // Where Claude Code and Codex keep their sign-in, where this shell moved it.
    for k in ["CODEX_HOME", "CLAUDE_CONFIG_DIR"] {
        if let Some(v) = std::env::var_os(k).filter(|v| !v.is_empty()) {
            env.push((k.to_string(), v.to_string_lossy().into_owned()));
        }
    }
    env
}

/// The launchd agent for `exe front --dir dir`, with `env` in its environment.
pub fn plist_text(exe: &Path, dir: &Path, env: &[(String, String)]) -> String {
    let x = |p: &Path| xml_escape(&p.display().to_string());
    let log = dir.join("logs").join("front.log");
    let env_xml = if env.is_empty() {
        String::new()
    } else {
        let mut s = String::from("    <key>EnvironmentVariables</key>\n    <dict>\n");
        for (k, v) in env {
            s += &format!(
                "        <key>{}</key>\n        <string>{}</string>\n",
                xml_escape(k),
                xml_escape(v)
            );
        }
        s + "    </dict>\n"
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!--
  AmpUp Memory's front (ampup-memory front), a personal memory's public door, kept running from login.
  The front keeps the engine serving: it starts the engine when it isn't (after a reboot) and again when it stops,
  with backoff, in a clean environment, with the keyed port. It stands aside
  while a backup, restore or import holds the start lock, and where the engine's own service serves the directory.
-->
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCHD_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>front</string>
        <string>--dir</string>
        <string>{dir}</string>
    </array>
{env_xml}    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>WorkingDirectory</key>
    <string>{dir}</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        exe = x(exe),
        dir = x(dir),
        log = x(&log),
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
