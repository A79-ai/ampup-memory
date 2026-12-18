//! The local server (`ampup-memory serve --local` on 127.0.0.1:[`port`]): the memory in personal mode ([`personal`]).
//! Elsewhere the memory is the server named or signed in to, else a local server found answering ([`found`]), else
//! the plugin's own ([`default_server`]); only personal mode starts one. A session's start (or the MCP bridge, which an agent may start first) starts it when
//! nothing answers there ([`autostart`]), so nobody keeps a terminal open for it. Started as
//! `serve --local --background`, it serves the same directory (`~/.ampup-memory`) with the same model (`llm.json`
//! there) and the same settings ([`carried_env`]) as `ampup-memory service install`'s service, so either one
//! serves the memory the other kept. Where no model is saved yet, the first start saves the one the agent's
//! environment names, as `service install` does (`ampup-memory service save-model`); the server itself never gets
//! a key in its environment. In personal mode it starts clean, as personal mode's own server starts the engine:
//! HOME, PATH and the locale alone, embeddings local and telemetry off ([`PERSONAL_SETTINGS`]), and the model only
//! the one `llm.json` already holds (a key in the agent's environment is never adopted).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

/// The local server's port unless [`PORT_VAR`] or personal mode's file names another ([`port`]).
pub const PORT: u16 = 8080;
/// The local server at [`PORT`]; [`url`] is the one at the port in use.
pub const URL: &str = "http://127.0.0.1:8080";
/// The local server's port, over personal mode's and [`PORT`]: the hooks, the MCP bridge, a session's start and
/// the plugin's launcher all call it there.
pub const PORT_VAR: &str = "AMPUP_MEMORY_LOCAL_PORT";
/// `1` (or `on`, `true`, `yes`) turns personal mode on, `0` (or `off`, `false`, `no`) off, whatever [`PERSONAL_FILE`]
/// says.
pub const PERSONAL_VAR: &str = "AMPUP_MEMORY_PERSONAL";
/// In the data directory (`~/.ampup-memory`), written by whatever sets personal mode up: its presence turns personal
/// mode on. `{"version": 1, "port": 8080, "created": "<RFC 3339>"}`.
pub const PERSONAL_FILE: &str = "personal.json";

/// Personal mode's file ([`PERSONAL_FILE`]), as far as the client reads it.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Personal {
    #[serde(default)]
    pub version: u32,
    /// The local server's port, where [`PORT_VAR`] doesn't name one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    /// Whatever else the file holds, kept as it is when it is written again.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// Personal mode's file in `dir`, where there is one: a file that can't be read as JSON still turns personal mode
/// on (its port is the default).
pub fn personal_file_in(dir: &Path) -> Option<Personal> {
    let text = std::fs::read_to_string(dir.join(PERSONAL_FILE)).ok()?;
    Some(serde_json::from_str(&text).unwrap_or_default())
}

/// Personal mode's file in the data directory, where there is one.
pub fn personal_file() -> Option<Personal> {
    personal_file_in(&data_dir())
}

/// [`PERSONAL_VAR`]'s word: Some(true) on, Some(false) off, None unset (or a word it doesn't know).
fn personal_var() -> Option<bool> {
    let v = std::env::var(PERSONAL_VAR).unwrap_or_default();
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

/// Set by the plugin's launcher to the plugin's own server: the memory where nothing names a server and nobody
/// signed in to one.
pub const DEFAULT_SERVER_VAR: &str = "AMPUP_MEMORY_DEFAULT_SERVER";

/// The memory where neither `AMPUP_MEMORY_URL` nor a sign-in names a server: in personal mode the local server, else
/// the plugin's own ([`DEFAULT_SERVER_VAR`]), else none (the person names one with `join`).
pub fn default_server() -> Option<String> {
    if personal() {
        return Some(url());
    }
    std::env::var(DEFAULT_SERVER_VAR)
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
}

/// How long [`found`] gives 127.0.0.1:[`port`] to say it is an AmpUp Memory server, all told. A refused
/// connection (nothing there, the common case) answers at once, and a server here answers `/ready` in a
/// millisecond or two: only another program holding the port and saying nothing costs this, on each hook.
const FIND_WITHIN: Duration = Duration::from_millis(250);

/// Outside personal mode, where neither `AMPUP_MEMORY_URL` nor a sign-in names a server, the hooks, the MCP bridge
/// and the MCP entries `hooks install` writes use a local server this finds before [`default_server`], so a person
/// running `serve --local` reaches it without setting anything (`join` keeps [`default_server`]: a local server
/// needs no sign-in).
///
/// The local server's URL where an AmpUp Memory server answers on 127.0.0.1:[`port`] and isn't stopping: its
/// `/ready`, which needs no credentials, is JSON naming its writer's `lease` (as `ampup-memory service` checks the
/// port). Another program holding the port, a server going away (`stopping`), or nothing within [`FIND_WITHIN`]:
/// None. Plain `std::net`, so a hook that sends nothing never builds an HTTP client. An answer is kept a few
/// seconds: a hook builds its client more than once, and the MCP bridge asks again while it has no server to use.
pub fn found() -> Option<String> {
    static FOUND: std::sync::Mutex<Option<(std::time::Instant, Option<String>)>> =
        std::sync::Mutex::new(None);
    let mut kept = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, url)) = kept.as_ref()
        && at.elapsed() < Duration::from_secs(5)
    {
        return url.clone();
    }
    let port = port();
    let url = (holder(port) == Holder::Ours { stopping: false })
        .then(|| format!("http://127.0.0.1:{port}"));
    *kept = Some((std::time::Instant::now(), url.clone()));
    url
}

/// What holds 127.0.0.1:`port`, by its `/ready` ([`found`], [`answers`]).
#[derive(Debug, PartialEq)]
enum Holder {
    /// Nothing accepts a connection there.
    Nothing,
    /// An AmpUp Memory server, ready or warming up; `stopping` where it is going away.
    Ours { stopping: bool },
    /// Another program, or one that said nothing within [`FIND_WITHIN`].
    Other,
}

/// [`found`]'s and [`answers`]'s check of 127.0.0.1:`port`.
fn holder(port: u16) -> Holder {
    use std::io::{Read, Write};
    let started = std::time::Instant::now();
    let left = || {
        FIND_WITHIN
            .checked_sub(started.elapsed())
            .filter(|d| !d.is_zero())
    };
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut s) = std::net::TcpStream::connect_timeout(&addr, FIND_WITHIN) else {
        return Holder::Nothing;
    };
    let ask = b"GET /ready HTTP/1.0\r\nHost: 127.0.0.1\r\nAccept: application/json\r\n\r\n";
    if s.set_write_timeout(left()).is_err() || s.write_all(ask).is_err() {
        return Holder::Other;
    }
    // HTTP/1.0: the server closes the connection after its answer, which is small; a few KB is plenty.
    let mut got = Vec::new();
    let mut buf = [0u8; 2048];
    while got.len() < 16 * 1024 {
        let Some(t) = left() else {
            return Holder::Other;
        };
        if s.set_read_timeout(Some(t)).is_err() {
            return Holder::Other;
        }
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(_) => return Holder::Other,
        }
    }
    let text = String::from_utf8_lossy(&got);
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b.trim());
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(v) if v.get("ready").is_some() && v.get("lease").is_some() => Holder::Ours {
            stopping: v["stopping"] == true,
        },
        _ => Holder::Other,
    }
}

/// Personal mode: one person's memory, on this machine alone. On where [`PERSONAL_VAR`] says so, else where the
/// data directory holds [`PERSONAL_FILE`]. In it the memory is the local server whatever sign-in is saved (an
/// `AMPUP_MEMORY_URL` set still wins), the client never updates itself, and a session's start starts the server.
pub fn personal() -> bool {
    personal_var().unwrap_or_else(|| data_dir().join(PERSONAL_FILE).exists())
}

/// The local server's port: [`PORT_VAR`], else personal mode's file's, else [`PORT`].
pub fn port() -> u16 {
    let var = std::env::var(PORT_VAR).ok();
    if let Some(p) = var.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        match p.parse::<u16>() {
            Ok(p) if p > 0 => return p,
            _ => eprintln!(
                "{}: {PORT_VAR}={p:?} isn't a port: ignored",
                crate::naming::CLIENT_BIN
            ),
        }
    }
    personal_file().and_then(|f| f.port).unwrap_or(PORT)
}

/// The local server's URL, at [`port`].
pub fn url() -> String {
    format!("http://127.0.0.1:{}", port())
}

/// Whether `url` is a server on this machine's loopback (`127.0.0.1`, `localhost`, `::1`), by its host as parsed:
/// `http://127.0.0.1.example.com` is not one. In personal mode such a server is the person's own, which serves its
/// one org: an org, team or scope from the environment is dropped for it, as for the local server by default.
pub fn loopback(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}
/// Names a file a process writes its output (stdout and stderr) to, capped: set by the service's unit and by
/// `serve --local --background`.
pub const LOG_VAR: &str = "AMPUP_MEMORY_LOG_FILE";
/// `0` (or `off`, `false`, `no`): a session's start never starts the local server.
pub const AUTOSTART_VAR: &str = "AMPUP_MEMORY_AUTOSTART";
/// Held while a start is under way, by the starter `serve --local --background` until its server is ready (or it
/// gives up), so sessions starting at once start one server between them.
const LOCK: &str = "autostart.lock";

/// The tokens a source a local server reads takes from its environment (`ampup-memory sources`), by their vendors'
/// own names, that the service can get from the login session instead of its unit file (`service install` says
/// how). A server started from here keeps them with the other sources' keys (`kept`), never in a file; the
/// service's unit doesn't carry them, and [`carried_env`] names them with the secrets left out.
pub const SOURCE_TOKENS: &[&str] = &["SLACK_BOT_TOKEN"];

/// The settings a local server started from here gets: `AMPUP_MEMORY_*` from this environment, but for the
/// model's (kept in `llm.json`), the client's own and the installer's; and the names of those left out as secrets.
pub fn carried_env() -> (Vec<(String, String)>, Vec<String>) {
    const NOT_THE_SERVERS: &[&str] = &[
        "AMPUP_MEMORY_LLM",
        "AMPUP_MEMORY_LLM_URL",
        "AMPUP_MEMORY_LLM_MODEL",
        "AMPUP_MEMORY_LLM_KEY",
        "AMPUP_MEMORY_LLM_COMMAND",
        "AMPUP_MEMORY_URL",
        "AMPUP_MEMORY_TOKEN",
        "AMPUP_MEMORY_CONTEXT",
        "AMPUP_MEMORY_ORG",
        "AMPUP_MEMORY_TEAM",
        "AMPUP_MEMORY_CONFIG_DIR",
        "AMPUP_MEMORY_CLIENT_UPDATE",
        "AMPUP_MEMORY_SCOPE",
        "AMPUP_MEMORY_VERSION",
        "AMPUP_MEMORY_REPO",
        AUTOSTART_VAR,
        LOG_VAR,
    ];
    let mut carried = vec![];
    let mut secret = vec![];
    for (k, v) in std::env::vars() {
        if SOURCE_TOKENS.contains(&k.as_str()) {
            secret.push(k);
            continue;
        }
        if !k.starts_with("AMPUP_MEMORY_")
            || NOT_THE_SERVERS.contains(&k.as_str())
            || k.starts_with("AMPUP_MEMORY_INSTALL")
            || v.contains('\n')
        {
            continue;
        }
        let names_a_file = k.ends_with("_FILE");
        if !names_a_file
            && ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL", "DSN"]
                .iter()
                .any(|w| k.contains(w))
        {
            secret.push(k);
        } else {
            carried.push((k, v));
        }
    }
    carried.sort();
    secret.sort();
    (carried, secret)
}

/// The rest of the environment a server started from here keeps: where home is, what runs, the locale, how it
/// reaches the network (a proxy, certificates, the embedding model's files), and the keys the sources it reads
/// take from its environment (in the process alone: none is written to a file, so the service has none but those
/// [`SOURCE_TOKENS`] it gets from the login session). Never a model key: the server reads its model from
/// `llm.json`, as the service does, so a key in an agent's environment isn't spent unasked.
fn kept(name: &str) -> bool {
    const KEEP: &[&str] = &[
        "LINEAR_API_KEY",
        "SENTRY_AUTH_TOKEN",
        "SENTRY_URL",
        "SLACK_BOT_TOKEN",
        "HOME",
        "PATH",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "LANG",
        "TZ",
        "HF_HOME",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
    ];
    KEEP.contains(&name.to_ascii_uppercase().as_str())
        || name.starts_with("LC_")
        || name.starts_with("XDG_")
}

/// The only variables a server started from here in personal mode gets from this environment, besides
/// [`PERSONAL_SETTINGS`]: where home is, what runs, the locale. Personal mode's own server starts the engine the same
/// way: no SENTRY_DSN, no deployment credential, no vendor key (the model's is in `llm.json`).
fn personal_kept(name: &str) -> bool {
    name == "HOME" || name == "PATH" || name == "LANG" || name.starts_with("LC_")
}

/// Set on a server started from here in personal mode: embeddings computed on this machine, no telemetry.
pub const PERSONAL_SETTINGS: &[(&str, &str)] = &[
    ("AMPUP_MEMORY_EMBED", "local"),
    ("AMPUP_MEMORY_TELEMETRY", "off"),
];

/// Whether a session's start may start the local server: on unless [`AUTOSTART_VAR`] says no (in personal mode too:
/// there it is how the memory comes up).
fn wanted() -> bool {
    let v = std::env::var(AUTOSTART_VAR).unwrap_or_default();
    !matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "0" | "off" | "false" | "no"
    )
}

/// Whether anything holds 127.0.0.1:`port`: an AmpUp Memory server, or another program (which a start would fail
/// on, so it isn't tried). An AmpUp Memory server that is stopping doesn't count: the start waits for it to go
/// (`serve --local --background` waits on a server whose `/ready` says it is stopping), then serves.
fn answers(port: u16) -> bool {
    !matches!(
        holder(port),
        Holder::Nothing | Holder::Ours { stopping: true }
    )
}

/// The server binary: this one where it is the full CLI (a harness's hooks installed by `ampup-memory hooks
/// install`), else `ampup-memory` where the installers put it (`AMPUP_MEMORY_INSTALL_DIR`, else `~/.local/bin`,
/// where uv and pipx put it too), else on the PATH. The client alone (the plugin's) serves nothing.
fn server_bin() -> Option<PathBuf> {
    let me = std::env::current_exe().ok();
    if let Some(me) = me.filter(|p| p.file_name().is_some_and(|n| n == crate::naming::BIN)) {
        return Some(me);
    }
    let file = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file());
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let install_dir = var("AMPUP_MEMORY_INSTALL_DIR")
        .map(PathBuf::from)
        .or_else(|| crate::naming::home_dir().map(|h| h.join(".local").join("bin")));
    let installed = install_dir.map(|d| d.join(crate::naming::BIN));
    if let Some(b) = installed.filter(|b| file(b)) {
        return Some(b);
    }
    std::env::split_paths(&var("PATH")?)
        .map(|d| d.join(crate::naming::BIN))
        .find(|b| file(b))
}

/// The directory a local server keeps its memory in and its log under: `~/.ampup-memory` (still `~/.memstore`
/// where moving it failed), as `serve --local` and `service install` default to.
pub fn data_dir() -> PathBuf {
    crate::naming::current_state_dir()
}

/// Opens [`LOCK`] in `dir`, locked: None where a start is already under way.
fn lock(dir: &Path) -> Result<Option<std::fs::File>> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK))
        .with_context(|| format!("{}", dir.join(LOCK).display()))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// What a session's start found of the local server.
#[derive(Debug, PartialEq)]
pub enum Start {
    /// Something answers on the port already, or a start is under way.
    Answering,
    /// Started now, by this pid (the starter, which returns once its server is ready), learning with this model.
    Started(u32, Model),
    /// [`AUTOSTART_VAR`] says no.
    Off,
    /// No server binary on this machine: the plugin installs the client alone.
    NotInstalled,
}

/// The model a server started from here learns with.
#[derive(Debug, PartialEq)]
pub enum Model {
    /// The one saved in `llm.json` before (by `service install`, a first `serve --local`, an earlier start).
    Kept,
    /// Saved now from the agent's environment: what was saved and where, in words (never the key).
    Saved(String),
    /// None: the server keeps and searches memory but learns nothing.
    Missing,
}

/// How long saving the model may take: a binary reading its environment and writing a file.
const SAVE_WITHIN: Duration = Duration::from_secs(5);

/// Where `dir` has no `llm.json`, the model this environment names, saved there by `bin service save-model`: the
/// code `service install` saves it with, in a process of its own that ends at once, so the key never reaches the
/// server's environment or command line. A model saved before is never touched.
fn save_model(bin: &Path, dir: &Path) -> Model {
    let saved = || std::fs::symlink_metadata(dir.join("llm.json")).is_ok();
    if saved() {
        return Model::Kept;
    }
    let child = std::process::Command::new(bin)
        .args(["service", "save-model"])
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return Model::Missing;
    };
    let started = std::time::Instant::now();
    let done = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.success(),
            Ok(None) if started.elapsed() < SAVE_WITHIN => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let mut said = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = std::io::Read::read_to_string(&mut out, &mut said);
    }
    let said = said.trim();
    match done && !said.is_empty() && saved() {
        true => Model::Saved(said.to_string()),
        false => Model::Missing,
    }
}

/// At a session's start, where the memory is the local default: nothing answering on 127.0.0.1:[`port`], starts
/// `ampup-memory serve org <port> --local --background` detached and returns at once (the starter waits for its server, not
/// the session). Sessions starting at once start one: the starter holds [`LOCK`] until its server is ready, and
/// a start that finds it held leaves it to that one.
pub fn autostart() -> Result<Start> {
    if !wanted() {
        return Ok(Start::Off);
    }
    let port = port();
    if answers(port) {
        return Ok(Start::Answering);
    }
    let Some(bin) = server_bin() else {
        return Ok(Start::NotInstalled);
    };
    let dir = data_dir();
    let logs = dir.join("logs");
    std::fs::create_dir_all(&logs).with_context(|| format!("{}", logs.display()))?;
    let Some(held) = lock(&dir)? else {
        return Ok(Start::Answering);
    };
    // Checked again holding the lock: a start that finished between the first look and the lock left a server.
    if answers(port) {
        return Ok(Start::Answering);
    }
    // In personal mode the model is the one personal mode's setup saved: a key that happens to be in an agent's
    // environment is never adopted into `llm.json`.
    let personal = personal();
    let model = match personal {
        true if std::fs::symlink_metadata(dir.join("llm.json")).is_ok() => Model::Kept,
        true => Model::Missing,
        false => save_model(&bin, &dir),
    };
    // The starter's own lines (a server that stopped at once, a port taken meanwhile) go where the server's do.
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("serve.log"))?;
    let mut cmd = std::process::Command::new(&bin);
    // The scope and port before `--local`, which would otherwise take the scope for its directory.
    cmd.args(["serve", "org", &port.to_string(), "--local", "--background"])
        .current_dir(&dir)
        .env_clear();
    match personal {
        // Personal mode: the clean environment personal mode's own server starts the engine with.
        true => cmd
            .envs(std::env::vars().filter(|(k, _)| personal_kept(k)))
            .envs(PERSONAL_SETTINGS.iter().copied()),
        false => cmd
            .envs(std::env::vars().filter(|(k, _)| kept(k)))
            .envs(carried_env().0),
    };
    cmd
        // The lock, held by the starter (its stdin) until it exits: once its server is ready, or it gave up.
        .stdin(held)
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group: a harness ending the hook's group doesn't end the start.
        cmd.process_group(0);
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("couldn't start {}", bin.display()))?;
    Ok(Start::Started(child.id(), model))
}

/// In the copy a session's start hands its calls to: where a start is under way, waits for it (its server ready,
/// or the starter given up) up to `within`, so the session opens on the server it started rather than failing at
/// once. Nothing to wait for: returns at once.
pub async fn wait_for_start(within: Duration) {
    let dir = data_dir();
    let started = std::time::Instant::now();
    while started.elapsed() < within {
        match lock(&dir) {
            Ok(None) => tokio::time::sleep(Duration::from_millis(300)).await,
            _ => return,
        }
    }
}

/// The session's line for a server started now: the model it saved, or how to give it one; none where it learns
/// with the model saved before.
pub fn started_line(model: &Model) -> Option<String> {
    let url = url();
    match model {
        Model::Kept => None,
        Model::Saved(what) => Some(format!(
            "AmpUp Memory started its local server ({url}) and saved the model it learns with from this \
             environment ({what}). Tell the user once, briefly, then carry on with their request."
        )),
        Model::Missing if personal() => Some(format!(
            "AmpUp Memory started its local server ({url}) with no model: it keeps and searches memory but learns \
             nothing until one is chosen. Tell the user once, briefly: `ampup-memory service save-model`, run with \
             AMPUP_MEMORY_LLM set to the one they choose (gemini with GEMINI_API_KEY, claude or codex for the CLI \
             they are signed in to, ollama, or openrouter, openai or anthropic with its key), saves it for the \
             server's next start (https://docs.ampup.ai/ampup-memory/configuration#models). Then carry on with \
             their request."
        )),
        Model::Missing => Some(format!(
            "AmpUp Memory started its local server ({url}) with no model: it keeps and searches memory but learns \
             nothing until one is set. Tell the user once, briefly: with a key in the environment \
             (OPENROUTER_API_KEY, ANTHROPIC_API_KEY or OPENAI_API_KEY), `ampup-memory service save-model` saves \
             it for the server's next start, or `ampup-memory service install` keeps the server always on with it \
             (https://docs.ampup.ai/ampup-memory/configuration#models). Then carry on with their request."
        )),
    }
}

/// The session's line in personal mode where the local server isn't installed: how to install it, said once at the
/// start. Windows has no server build: there personal mode can't run, and the memory is a team's server.
pub fn install_hint() -> String {
    if cfg!(windows) {
        return format!(
            "AmpUp Memory is off in this session: personal mode is on, and its local server (`{}`) doesn't run on \
             Windows. Tell the user once, briefly: turn personal mode off ({PERSONAL_VAR}=0, or delete {} in {}) \
             and sign in to their team's memory with /ampup-memory:login. Then carry on with their request.",
            crate::naming::BIN,
            PERSONAL_FILE,
            data_dir().display()
        );
    }
    format!(
        "AmpUp Memory is off in this session: personal mode is on, so the memory is a local server \
         (http://127.0.0.1:{}), and the server, `{}`, isn't installed on this machine (the plugin installs only the \
         client). Tell the user once, briefly: install it with `uv tool install ampup-memory-cli` or `curl -fsSL \
         https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh` and the next session starts \
         it. Then carry on with their request.",
        port(),
        crate::naming::BIN,
    )
}
