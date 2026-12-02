//! Tailscale: a stable `https://<mac>.<tailnet>.ts.net` name that follows the Mac between networks, with no port
//! forwarding. tailscaled terminates TLS on this Mac (its own Let's Encrypt certificate for the ts.net name) and
//! proxies plain HTTP to the front's loopback listener (`127.0.0.1:<port>`, never another interface): `funnel` makes
//! it public (cloud apps reach it through Tailscale's Funnel relays), `serve` keeps it to the tailnet (the person's
//! own devices).
//!
//! The mapping this program sets is exactly one web handler, `/` on `<name>:443`, proxying to
//! `http://127.0.0.1:<port>`, set with `tailscale funnel|serve --bg --https=443 --set-path=/ <target>` (kept by
//! tailscaled across reboots) and removed with `--set-path=/ off` (only that mount; `off` without `--set-path` would
//! remove every handler on the port). It never runs `tailscale funnel reset` or `serve reset`, never sets a mapping
//! over a handler that isn't its own, and never removes one that isn't.
//!
//! The CLI is found as `AMPUP_MEMORY_TAILSCALE` (a path; used alone when set, for tests), else `tailscale` on the
//! PATH, else inside the macOS app. Every call has stdin closed and a time limit: the CLI turns interactive
//! (opening a browser to enable HTTPS or Funnel) when a feature is missing, so the preflight checks those first.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A path to the Tailscale CLI, used instead of looking for it (tests point it at a stub).
pub const CLI_VAR: &str = "AMPUP_MEMORY_TAILSCALE";
/// Where the macOS app (App Store or Standalone) keeps the binary that is also its CLI.
pub const MAC_APP_CLI: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";
/// The HTTPS port tailscaled serves: one of Funnel's three (443, 8443, 10000), and the one Claude requires.
pub const HTTPS_PORT: u16 = 443;
/// The front's loopback listener port where front.json names none.
pub const DEFAULT_PORT: u16 = 8444;
/// The oldest CLI with `--bg` and `--set-path` (the serve/funnel CLI of 1.52).
const MIN_VERSION: (u32, u32) = (1, 52);
/// How long one CLI call may take.
const CALL_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Public: anyone on the internet reaches it through Tailscale Funnel (cloud apps: Claude, ChatGPT, ...)
    Funnel,
    /// Tailnet only: your own devices running Tailscale
    Serve,
    /// Remove the mapping this program set (never anyone else's) and stop using Tailscale
    Off,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Funnel => "funnel",
            Mode::Serve => "serve",
            Mode::Off => "off",
        }
    }
}

/// front.json `tailscale`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// funnel or serve (`off` removes the whole entry).
    pub mode: Mode,
    /// The front's plain-HTTP listener on 127.0.0.1, where tailscaled proxies [default: 8444].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// This machine's ts.net name as last seen (`connect` prints it when the CLI doesn't answer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Config {
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(DEFAULT_PORT)
    }

    pub fn target(&self) -> String {
        target(self.port())
    }

    pub fn public(&self) -> bool {
        self.mode == Mode::Funnel
    }
}

/// What tailscaled proxies to.
pub fn target(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Something in the way, with what fixes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub why: String,
    pub fix: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}\n  fix: {}", self.why, self.fix)
    }
}

fn problem(why: impl Into<String>, fix: impl Into<String>) -> Problem {
    Problem {
        why: why.into(),
        fix: fix.into(),
    }
}

/// The Tailscale CLI: the override where set (even when it doesn't exist: never another binary), else on the
/// PATH, else the macOS app's.
pub fn find_cli() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os(CLI_VAR).filter(|v| !v.is_empty()) {
        let p = PathBuf::from(v);
        return p.is_file().then_some(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            let p = d.join("tailscale");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let app = Path::new(MAC_APP_CLI);
    app.is_file().then(|| app.to_path_buf())
}

fn no_cli() -> Problem {
    if let Some(v) = std::env::var_os(CLI_VAR).filter(|v| !v.is_empty()) {
        return problem(
            format!("{CLI_VAR}={} isn't a file", v.to_string_lossy()),
            format!("point {CLI_VAR} at the Tailscale CLI, or unset it"),
        );
    }
    problem(
        format!("Tailscale isn't installed: no `tailscale` on the PATH and no {MAC_APP_CLI}"),
        "install Tailscale (https://tailscale.com/download/mac), open it and log in",
    )
}

/// What one CLI call said.
#[derive(Debug)]
pub struct Said {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs the CLI with `args`, stdin closed, within [`CALL_LIMIT`] (killed after).
pub fn call(cli: &Path, args: &[&str]) -> Result<Said> {
    let mut child = Command::new(cli)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow!("run {}: {e}", cli.display()))?;
    let drain = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(mut r) = r {
                let _ = r.read_to_string(&mut s);
            }
            s
        })
    };
    let out = drain(
        child
            .stdout
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    );
    let err = drain(
        child
            .stderr
            .take()
            .map(|r| Box::new(r) as Box<dyn Read + Send>),
    );
    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if started.elapsed() > CALL_LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "`tailscale {}` didn't finish in {} s (is it waiting for a browser?)",
                args.join(" "),
                CALL_LIMIT.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    Ok(Said {
        ok: status.success(),
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

/// What `tailscale status --json` says about this machine.
#[derive(Debug, Clone, Default)]
pub struct Node {
    pub backend: String,
    /// Self.DNSName, without its trailing dot, lowercased.
    pub name: String,
    pub magic_dns: Option<bool>,
    pub cert_domains: Vec<String>,
    /// Self.CapMap keys and Self.Capabilities.
    pub caps: Vec<String>,
    pub version: String,
}

impl Node {
    pub fn parse(v: &Value) -> Node {
        let me = &v["Self"];
        let mut caps: Vec<String> = me["CapMap"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        for c in me["Capabilities"].as_array().into_iter().flatten() {
            if let Some(c) = c.as_str()
                && !caps.iter().any(|x| x == c)
            {
                caps.push(c.to_string());
            }
        }
        Node {
            backend: v["BackendState"].as_str().unwrap_or("").to_string(),
            name: clean_name(me["DNSName"].as_str().unwrap_or("")),
            magic_dns: v["CurrentTailnet"]["MagicDNSEnabled"].as_bool(),
            cert_domains: v["CertDomains"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d.as_str().map(str::to_string))
                .collect(),
            caps,
            version: v["Version"].as_str().unwrap_or("").to_string(),
        }
    }

    fn has(&self, cap: &str) -> bool {
        self.caps.iter().any(|c| c == cap)
    }

    /// The ports the tailnet lets this node Funnel (the funnel-ports attribute), where it names them.
    fn funnel_ports(&self) -> Option<Vec<u16>> {
        let prefix = "https://tailscale.com/cap/funnel-ports?";
        self.caps.iter().find_map(|c| {
            let q = c.strip_prefix(prefix)?;
            let ports = q.split('&').find_map(|kv| kv.strip_prefix("ports="))?;
            let mut v = Vec::new();
            for p in ports.split(',') {
                match p.split_once('-') {
                    Some((a, b)) => {
                        if let (Ok(a), Ok(b)) = (a.parse::<u16>(), b.parse::<u16>())
                            && a <= HTTPS_PORT
                            && HTTPS_PORT <= b
                        {
                            v.push(HTTPS_PORT);
                        }
                    }
                    None => v.extend(p.parse::<u16>().ok()),
                }
            }
            Some(v)
        })
    }
}

/// A DNS name as tailscaled gives it (`mac.example.ts.net.`), as a host: no trailing dot, lowercase.
pub fn clean_name(n: &str) -> String {
    n.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// `major.minor` of a version string (`1.78.1-t…`, or `tailscale version`'s first line).
fn version(v: &str) -> Option<(u32, u32)> {
    let first = v.lines().next()?.trim();
    let mut it = first.split(['.', '-']);
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

/// Whether Tailscale is ready for `mode` on this machine: the CLI, logged in and running, MagicDNS, HTTPS
/// certificates, and for Funnel the tailnet's `funnel` node attribute (and port 443 among its Funnel ports).
/// Its name where it is.
pub fn check(node: &Node, mode: Mode) -> Result<String, Problem> {
    if let Some(v) = version(&node.version)
        && v < MIN_VERSION
    {
        return Err(problem(
            format!(
                "Tailscale {} is too old (this needs {}.{} or later, for `--bg` and `--set-path`)",
                node.version, MIN_VERSION.0, MIN_VERSION.1
            ),
            "update Tailscale",
        ));
    }
    match node.backend.as_str() {
        "Running" => {}
        "NeedsLogin" | "NeedsMachineAuth" | "NoState" => {
            return Err(problem(
                format!("Tailscale isn't logged in (it says {})", node.backend),
                "log in: open Tailscale and sign in (or `tailscale up`), and approve this machine if your tailnet \
                 asks",
            ));
        }
        "Stopped" => {
            return Err(problem(
                "Tailscale is stopped (disconnected)",
                "connect it: Tailscale's menu > Connect, or `tailscale up`",
            ));
        }
        other => {
            return Err(problem(
                format!(
                    "Tailscale isn't running yet (it says {})",
                    if other.is_empty() { "nothing" } else { other }
                ),
                "wait for it to connect, or open Tailscale and connect",
            ));
        }
    }
    if node.magic_dns == Some(false) || node.name.is_empty() {
        return Err(problem(
            "MagicDNS is off for your tailnet, so this machine has no ts.net name",
            "admin console (https://login.tailscale.com/admin/dns) > DNS > Enable MagicDNS",
        ));
    }
    if node.cert_domains.is_empty() {
        return Err(problem(
            "HTTPS certificates aren't enabled for your tailnet, so tailscaled can't serve https://"
                .to_string() + &node.name,
            "admin console (https://login.tailscale.com/admin/dns) > DNS > HTTPS Certificates > Enable HTTPS \
             (your machine names then appear in the public Certificate Transparency logs)",
        ));
    }
    if mode == Mode::Funnel {
        if !node.has("funnel") {
            return Err(problem(
                "Funnel isn't allowed for this machine (your tailnet policy gives it no `funnel` node attribute)",
                "admin console (https://login.tailscale.com/admin/acls) > Access controls: add to the policy file \
                 \"nodeAttrs\": [{\"target\": [\"autogroup:member\"], \"attr\": [\"funnel\"]}] (or name just \
                 yourself), and save",
            ));
        }
        if let Some(ports) = node.funnel_ports()
            && !ports.contains(&HTTPS_PORT)
        {
            return Err(problem(
                format!(
                    "your tailnet allows Funnel on ports {ports:?} only, and this needs {HTTPS_PORT} (Claude \
                     connects to 443)"
                ),
                format!("allow port {HTTPS_PORT} for Funnel in your tailnet policy"),
            ));
        }
    }
    Ok(node.name.clone())
}

/// The CLI, and what `status --json` says.
pub fn node() -> Result<(PathBuf, Node), Problem> {
    let cli = find_cli().ok_or_else(no_cli)?;
    let said = call(&cli, &["status", "--json"])
        .map_err(|e| problem(format!("{e:#}"), "open Tailscale and connect"))?;
    let v: Option<Value> = serde_json::from_str(&said.stdout).ok();
    match v {
        // `status --json` prints the state even when it isn't Running (and exits non-zero then, on some versions).
        Some(v) if v.get("BackendState").is_some() => Ok((cli, Node::parse(&v))),
        _ => Err(problem(
            format!(
                "`tailscale status` failed: {}",
                first_line(&said.stderr, &said.stdout)
            ),
            "start Tailscale (open the app, or start tailscaled) and log in",
        )),
    }
}

fn first_line(a: &str, b: &str) -> String {
    let s = if a.trim().is_empty() { b } else { a };
    s.trim()
        .lines()
        .next()
        .unwrap_or("no output")
        .chars()
        .take(300)
        .collect()
}

/// What `<name>:443` serves now, as far as this program's mapping goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mapping {
    /// `/` proxies to this front; `funnel`: public.
    Ours { funnel: bool },
    /// Nothing on `/` there.
    Missing,
    /// Something that isn't this program's is there (said what).
    Theirs(String),
}

/// `/` on `name:443` in a serve config (`tailscale funnel status --json`: the ServeConfig, or `null`), and whether
/// anything else on that port would be swept along (Funnel and serve apply to a whole port).
pub fn mapping(sc: &Value, name: &str, port: u16) -> Mapping {
    let hp = format!("{name}:{HTTPS_PORT}");
    let want = target(port);
    let tcp_forward = |sc: &Value| {
        sc["TCP"][HTTPS_PORT.to_string()]["TCPForward"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    };
    if tcp_forward(sc) {
        return Mapping::Theirs(format!("port {HTTPS_PORT} forwards raw TCP"));
    }
    for (_, fg) in sc["Foreground"].as_object().into_iter().flatten() {
        if tcp_forward(fg) || fg["Web"].get(&hp).is_some() {
            return Mapping::Theirs(format!(
                "a `tailscale serve` or `funnel` running in a terminal uses {hp}"
            ));
        }
    }
    let handlers = sc["Web"][&hp]["Handlers"].as_object();
    let mut others: Vec<&str> = handlers
        .into_iter()
        .flatten()
        .filter(|(m, _)| m.as_str() != "/")
        .map(|(m, _)| m.as_str())
        .collect();
    others.sort();
    let root = handlers.and_then(|h| h.get("/"));
    let funnel = sc["AllowFunnel"][&hp].as_bool().unwrap_or(false);
    match root {
        Some(h) => {
            let proxy = h["Proxy"].as_str().unwrap_or("").trim_end_matches('/');
            if proxy != want {
                let what = if !proxy.is_empty() {
                    format!("proxies to {proxy}")
                } else if h.get("Path").is_some() {
                    "serves files".into()
                } else {
                    "serves something else".into()
                };
                Mapping::Theirs(format!("/ on {hp} {what}"))
            } else if !others.is_empty() {
                Mapping::Theirs(format!(
                    "{hp} also serves {} (not this program's), which `{}` would change too",
                    others.join(", "),
                    if funnel { "serve" } else { "funnel" }
                ))
            } else {
                Mapping::Ours { funnel }
            }
        }
        None if !others.is_empty() => Mapping::Theirs(format!(
            "{hp} serves {} (not this program's): Funnel and serve settings apply to the whole port",
            others.join(", ")
        )),
        None => Mapping::Missing,
    }
}

/// The serve config now (`tailscale funnel status --json`).
pub fn serve_config(cli: &Path) -> Result<Value> {
    let said = call(cli, &["funnel", "status", "--json"])?;
    if !said.ok {
        bail!(
            "`tailscale funnel status` failed: {}",
            first_line(&said.stderr, &said.stdout)
        );
    }
    let t = said.stdout.trim();
    if t.is_empty() || t == "null" {
        return Ok(Value::Null);
    }
    serde_json::from_str(t).map_err(|e| anyhow!("`tailscale funnel status --json`: {e}"))
}

fn access_hint(stderr: &str) -> &'static str {
    if stderr.to_ascii_lowercase().contains("access denied") {
        " (tailscaled lets only root or its operator change serve settings: run `sudo tailscale set \
         --operator=$USER` once)"
    } else {
        ""
    }
}

/// The argv that sets the mapping for `mode`.
pub fn set_args(mode: Mode, port: u16) -> Vec<String> {
    vec![
        mode.name().to_string(),
        "--bg".into(),
        format!("--https={HTTPS_PORT}"),
        "--set-path=/".into(),
        target(port),
    ]
}

/// The argv that removes it (`/` only).
pub fn off_args(funnel: bool) -> Vec<String> {
    vec![
        if funnel { "funnel" } else { "serve" }.to_string(),
        format!("--https={HTTPS_PORT}"),
        "--set-path=/".into(),
        "off".into(),
    ]
}

/// Makes `<name>:443` proxy to this front, public or not as `mode` says: checks first (the preflight), sets it
/// where it isn't so (never over someone else's), and reads it back. The name.
pub fn ensure(mode: Mode, port: u16) -> Result<String, Problem> {
    let (cli, node) = node()?;
    let name = check(&node, mode)?;
    let sc = serve_config(&cli).map_err(|e| problem(format!("{e:#}"), "check Tailscale"))?;
    let want_funnel = mode == Mode::Funnel;
    match mapping(&sc, &name, port) {
        Mapping::Ours { funnel } if funnel == want_funnel => return Ok(name),
        Mapping::Theirs(what) => {
            return Err(problem(
                format!("{what}; this program changes nothing there"),
                format!(
                    "move it off port {HTTPS_PORT} (`tailscale funnel status` lists it), then run this again"
                ),
            ));
        }
        _ => {}
    }
    let args = set_args(mode, port);
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let said = call(&cli, &a).map_err(|e| problem(format!("{e:#}"), "check Tailscale"))?;
    if !said.ok {
        return Err(problem(
            format!(
                "`tailscale {}` failed: {}{}",
                args.join(" "),
                first_line(&said.stderr, &said.stdout),
                access_hint(&said.stderr)
            ),
            "fix what it says, then run this again",
        ));
    }
    let sc = serve_config(&cli).map_err(|e| problem(format!("{e:#}"), "check Tailscale"))?;
    match mapping(&sc, &name, port) {
        Mapping::Ours { funnel } if funnel == want_funnel => Ok(name),
        other => Err(problem(
            format!("Tailscale took the command but serves {other:?} on {name}:{HTTPS_PORT}"),
            "check `tailscale funnel status`",
        )),
    }
}

/// What `off` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Removed {
    Done,
    NothingOurs,
    /// Someone else's handler is there: left as it is.
    LeftTheirs(String),
}

/// Removes this program's mapping (`/` on `<name>:443` proxying to `port`), and nothing else.
pub fn remove(port: u16) -> Result<Removed, Problem> {
    let cli = find_cli().ok_or_else(no_cli)?;
    let said = call(&cli, &["status", "--json"])
        .map_err(|e| problem(format!("{e:#}"), "open Tailscale"))?;
    let node = serde_json::from_str::<Value>(&said.stdout)
        .map(|v| Node::parse(&v))
        .unwrap_or_default();
    if node.name.is_empty() {
        return Err(problem(
            "Tailscale doesn't say this machine's name, so its mapping can't be found",
            "open Tailscale and connect, then run this again",
        ));
    }
    let sc = serve_config(&cli).map_err(|e| problem(format!("{e:#}"), "open Tailscale"))?;
    let funnel = match mapping(&sc, &node.name, port) {
        Mapping::Ours { funnel } => funnel,
        Mapping::Missing => return Ok(Removed::NothingOurs),
        Mapping::Theirs(what) => {
            // Ours may still be `/` with someone else's mounts beside it: only `/` is removed then.
            let root = sc["Web"][format!("{}:{HTTPS_PORT}", node.name)]["Handlers"]["/"]["Proxy"]
                .as_str()
                .unwrap_or("")
                .trim_end_matches('/')
                .to_string();
            if root != target(port) {
                return Ok(Removed::LeftTheirs(what));
            }
            sc["AllowFunnel"][format!("{}:{HTTPS_PORT}", node.name)]
                .as_bool()
                .unwrap_or(false)
        }
    };
    let args = off_args(funnel);
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let said = call(&cli, &a).map_err(|e| problem(format!("{e:#}"), "open Tailscale"))?;
    if !said.ok {
        return Err(problem(
            format!(
                "`tailscale {}` failed: {}{}",
                args.join(" "),
                first_line(&said.stderr, &said.stdout),
                access_hint(&said.stderr)
            ),
            format!("remove it by hand: tailscale {}", args.join(" ")),
        ));
    }
    Ok(Removed::Done)
}

/// This machine's ts.net name now, if the CLI answers.
pub fn current_name() -> Option<String> {
    node().ok().map(|(_, n)| n.name).filter(|n| !n.is_empty())
}

/// For `status` and `doctor`: whether it's ready, the name, and the mapping.
pub struct Seen {
    pub name: Option<String>,
    pub ready: Result<(), Problem>,
    pub mapping: Option<Mapping>,
}

pub fn look(c: &Config) -> Seen {
    let (cli, node) = match node() {
        Ok(n) => n,
        Err(p) => {
            return Seen {
                name: c.name.clone(),
                ready: Err(p),
                mapping: None,
            };
        }
    };
    let ready = check(&node, c.mode).map(|_| ());
    let name = (!node.name.is_empty()).then(|| node.name.clone());
    let mapping = name
        .as_deref()
        .and_then(|n| serve_config(&cli).ok().map(|sc| mapping(&sc, n, c.port())));
    Seen {
        name: name.or_else(|| c.name.clone()),
        ready,
        mapping,
    }
}
