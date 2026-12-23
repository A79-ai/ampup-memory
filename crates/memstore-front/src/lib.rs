//! The front: a personal memory's public door, `ampup-memory front`, and the commands around it (`connect`,
//! `devices`, `ca`).
//!
//! It runs as a process of its own, never inside `serve`, and only on a data directory set up for personal mode
//! (`personal.json`). It talks to the engine the way any other program on the machine would, over loopback HTTP: it
//! forwards callers to the engine's keyed port (which takes keys only, never this machine's admin), and mints and
//! revokes their engine keys through `/admin` on the engine's local port. Public traffic (Tailscale Funnel delivers
//! it from 127.0.0.1) reaches the front's own listener alone, which forwards nothing but to the keyed port.
//!
//! - [`front`]: the listener (TLS with a certificate from ACME or the local CA, or plain HTTP on loopback behind
//!   Tailscale), rate limits and the forwarding, and the engine's keeper.
//! - [`oauth`]: OAuth for cloud apps (Claude, ChatGPT, the Gemini app, ...): pairing with a code typed into
//!   `connect`, short-lived access tokens standing for each app's own engine key, `devices list|revoke|add`.
//! - [`apps`]: each cloud app's steps, and the instructions to paste into it.

// Without `personal`, the helpers only its commands use (engine stop/restart, backups' file helpers) go unused.
#![cfg_attr(not(feature = "personal"), allow(dead_code))]

pub mod apps;
mod engine;
mod files;
pub mod front;
mod held;
pub mod oauth;
mod origins;
#[cfg(feature = "personal")]
pub mod personal;
mod supervise;

use std::path::PathBuf;

use anyhow::Result;

pub use front::ServeFlags as FrontFlags;
#[cfg(feature = "personal")]
pub use personal::{PERSONAL_ABOUT, PersonalCmd};

/// `ampup-memory front --help`.
pub const FRONT_ABOUT: &str = "Run the front, the always-on public door to a personal memory:
  - TLS with a certificate from the local CA (`ampup-memory ca init`; the default) or from ACME (`--acme <domain or
    IP>`, Let's Encrypt unless --acme-directory names another), renewed by itself;
  - or, with --tailscale funnel|serve, a plain-HTTP listener on 127.0.0.1 behind Tailscale: tailscaled ends TLS for
    https://<mac>.<tailnet>.ts.net on this Mac and proxies there (funnel: public, through Tailscale's relays;
    serve: your tailnet only). The name follows the Mac between networks; no port forwarding. --tailscale off
    removes the mapping this program set, nothing else;
  - /healthz and the OAuth routes answered here; every other request needs a bearer: a device key (msk_...)
    passes through, an OAuth access token is swapped for the engine key it stands for, anything else is refused;
  - forwarded to the engine's keyed port on 127.0.0.1 (never its local port, which is this machine's admin), with
    x-memstore-* and hop-by-hop headers dropped and X-Forwarded-For set; /mcp streams (SSE) as it comes;
  - per-IP and per-token rate limits, a cap on refused credentials, a body limit and timeouts (front.json
    `limits`); one log line per request, without bodies, query strings or tokens.
It runs as its own process, never inside `serve`, and only on a data directory set up for personal mode
(personal.json). It also keeps the engine serving: it starts it when it isn't (after a reboot) and again when it
stops, with backoff, in a clean environment with the keyed port; it stands aside while a backup, restore, import or
setup holds the start lock, and where the engine's own launchd or systemd service serves the directory.
It tells you of each write a paired app sent that the engine's safety check flagged, once (a notification on macOS,
a log line; `ampup-memory held list` shows it).
Flags given are saved in <dir>/front.json, so `front` alone (and the launchd agent) runs with them.
--install writes the launchd agent and says how to load it; it doesn't serve.";

/// `ampup-memory connect --help`.
pub const CONNECT_ABOUT: &str = "Connect a cloud app (Claude, ChatGPT, the Gemini app, Meta's Muse) to your memory:
  - opens a pairing window (10 minutes by default): only while it is open does the front register apps and
    answer their authorization requests;
  - prints the URL to add in the app as a custom connector (remote MCP server);
  - with --app claude, chatgpt, gemini, muse, perplexity or other: that app's steps on the web and the phone, and
    the instructions to paste into it so it runs sessions, searches and remembers (written to <dir>/apps/, with
    claude.ai's skill as a zip to upload), from the same template as the AmpUp Memory skills;
  - when the app opens its browser page, the page shows a 6-digit code: type that code here to approve it (no
    password, no public login page; the approval happens on this Mac). Lines are read from stdin.
The app gets its own held engine Reader key (it reads; what it writes waits for your approval, `ampup-memory held
list`) behind short-lived access tokens and rotating refresh tokens; a refresh token used twice revokes the
connection. `ampup-memory devices list` shows it, `devices revoke` ends it.";

/// `ampup-memory connect`'s flags.
#[derive(Debug, clap::Args)]
pub struct ConnectArgs {
    /// The data directory [default: ~/.ampup-memory]
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// The app (claude, chatgpt, gemini, muse, perplexity, other: its steps and instructions; any other name
    /// names the device), for its device name and lifetimes [default: from the app's own name]
    #[arg(long)]
    pub app: Option<String>,
    /// How long the window stays open
    #[arg(long, default_value_t = 10)]
    pub minutes: u64,
    /// The server URL to print [default: from front.json]
    #[arg(long)]
    pub url: Option<String>,
    /// Access token lifetime, minutes [default: 60 for known apps, else 30]
    #[arg(long)]
    pub access_minutes: Option<u64>,
    /// Refresh token lifetime, days (rotated at each use) [default: 30 for known apps, else 7]
    #[arg(long)]
    pub refresh_days: Option<u64>,
}

/// `ampup-memory devices`.
#[derive(Debug, clap::Subcommand)]
pub enum DevicesCmd {
    /// Connected apps and laptop keys, with their engine keys and when they expire
    List {
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Disconnect an app or a laptop: its tokens stop working at once, then its engine key is revoked
    Revoke {
        /// The device's name (from `devices list`)
        name: String,
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Make a key for one of your own laptops (reads and writes), printed once; run again to renew it
    Add {
        /// The laptop's name
        #[arg(long, value_name = "NAME")]
        laptop: String,
        /// How long the key lasts, days
        #[arg(long, default_value_t = 90)]
        days: u64,
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

/// `ampup-memory ca`.
#[derive(Debug, clap::Subcommand)]
pub enum CaCmd {
    /// Create the local CA (its key 0600 in <dir>/front/ca/, never in your keychain)
    Init {
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The front is <NAME>.local [default: this machine's local host name]
        #[arg(long)]
        name: Option<String>,
    },
    /// Write the CA's root certificate for phones and laptops, and say how each installs it
    Export {
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Where to write it [default: ./ampup-memory-ca.crt]
        #[arg(long)]
        to: Option<PathBuf>,
    },
}

/// `ampup-memory front`. Builds its own runtime: call it from outside any.
pub fn front(flags: FrontFlags) -> Result<bool> {
    front::serve(flags).map(|_| true)
}

/// `ampup-memory connect`: whether an app was connected.
pub fn connect(a: ConnectArgs) -> Result<bool> {
    oauth::cli::connect(a)
}

/// `ampup-memory devices ...`.
pub fn devices(cmd: DevicesCmd) -> Result<bool> {
    match cmd {
        DevicesCmd::List { dir } => oauth::cli::list(dir.as_deref()),
        DevicesCmd::Revoke { name, dir } => oauth::cli::revoke(dir.as_deref(), &name),
        DevicesCmd::Add { laptop, days, dir } => {
            oauth::cli::add_laptop(dir.as_deref(), &laptop, days)
        }
    }
    .map(|_| true)
}

/// `ampup-memory ca ...`.
pub fn ca(cmd: CaCmd) -> Result<bool> {
    match cmd {
        CaCmd::Init { dir, name } => front::ca::init(dir.as_deref(), name.as_deref()),
        CaCmd::Export { dir, to } => front::ca::export(dir.as_deref(), to.as_deref()),
    }
    .map(|_| true)
}

/// What to say of a task that ended with no result: fixed words, not a panic's message.
pub(crate) fn stopped(e: &tokio::task::JoinError) -> &'static str {
    match e.is_panic() {
        true => "a task panicked",
        false => "a task was cancelled",
    }
}
