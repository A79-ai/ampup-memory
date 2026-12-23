//! The engine as the front sees it: a separate process (this same binary's `serve --local`), probed over HTTP on
//! loopback, its data directory's lock and its listeners looked at from outside, and started by the front's keeper
//! ([`start`]). The front never runs the engine's code in its own process.
//!
//! The engine phones home only when its environment says to (a control-plane credential, a Sentry DSN, vendor
//! keys, embeddings through a vendor). An engine started from here gets a clean environment ([`clean_env`]): that
//! is the privacy guarantee.

use std::fs::File;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use memstore_client::settings;

use crate::files::{ENGINE_LOCK, START_LOCK};

/// The only variables an engine started from here gets from this environment, besides [`ENGINE_SETTINGS`]:
/// where home is, what runs, the locale, and who you are and where Claude Code and Codex keep their sign-in (a
/// model run through either finds it by these), and `AMPUP_MEMORY_EXTRACT_GOAL_BLIND`, so `=0` turns goal-blind
/// extraction off here too (a local engine refuses `set_settings`, so nothing else can). Never a key.
pub fn passed(name: &str) -> bool {
    matches!(
        name,
        "HOME"
            | "PATH"
            | "LANG"
            | "USER"
            | "LOGNAME"
            | "TMPDIR"
            | "CODEX_HOME"
            | "CLAUDE_CONFIG_DIR"
    ) || name == settings::EXTRACT_GOAL_BLIND.name
        || name.starts_with("LC_")
}

/// Set on every engine run from here: embeddings computed on this machine, no telemetry.
pub const ENGINE_SETTINGS: &[(&str, &str)] = &[
    (settings::EMBED.name, "local"),
    (settings::TELEMETRY.name, "off"),
];

/// `cmd` with an empty environment but HOME, PATH, the locale and [`ENGINE_SETTINGS`]: no SENTRY_DSN, no
/// AMPUP_MEMORY_DEPLOYMENT_CREDENTIAL, no vendor keys. [`start`] adds the browser origins the person allowed, where
/// there are any.
pub fn clean_env(cmd: &mut Command) -> &mut Command {
    cmd.env_clear();
    for (k, v) in std::env::vars_os() {
        if k.to_str().is_some_and(passed) {
            cmd.env(k, v);
        }
    }
    cmd.envs(ENGINE_SETTINGS.iter().copied())
}

/// What answers on 127.0.0.1:`port`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Answer {
    /// Nothing listens.
    Free,
    /// An AmpUp Memory engine: its `/ready` answered with `ready` and `lease`.
    Engine { ready: bool },
    /// Something else.
    Other,
}

/// Asks `GET /ready` on 127.0.0.1:`port`, the engine's readiness probe (no credentials, says nothing about anyone's
/// memory: `{"ready": bool, "lease": ..., ...}`).
pub fn probe(port: u16) -> Answer {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return Answer::Free;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!(
        "GET /ready HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    if s.write_all(req.as_bytes()).is_err() {
        return Answer::Other;
    }
    let mut buf = Vec::new();
    let _ = s.take(1 << 20).read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return Answer::Other;
    };
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body)
    } else {
        body.to_string()
    };
    match serde_json::from_str::<serde_json::Value>(body.trim()) {
        Ok(v) if v.get("ready").is_some() && v.get("lease").is_some() => Answer::Engine {
            ready: v["ready"] == true,
        },
        _ => Answer::Other,
    }
}

pub fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let Ok(n) = usize::from_str_radix(size.trim(), 16) else {
            break;
        };
        if n == 0 || rest.len() < n {
            break;
        }
        out.push_str(&rest[..n]);
        s = rest[n..].trim_start_matches("\r\n");
    }
    out
}

/// The pid listening on 127.0.0.1:`port`, by `lsof`; None where none, or `lsof` isn't there.
pub fn listener(port: u16) -> Option<u32> {
    let out = Command::new(tool("lsof"))
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.trim().parse().ok())
}

/// `name` from the PATH, else where macOS and Linux keep it.
fn tool(name: &str) -> PathBuf {
    for d in ["/usr/sbin", "/usr/bin", "/bin", "/sbin"] {
        let p = Path::new(d).join(name);
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from(name)
}

/// A process's command line, by `ps`.
pub fn command_of(pid: u32) -> Option<String> {
    let out = Command::new(tool("ps"))
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// The process holding `dir`'s engine lock (`<dir>/.lock`, which the engine holds while it owns the directory
/// and writes its pid into): Some(pid) while it is held (0 where the pid can't be read), None where nobody holds
/// it.
pub fn lock_holder(dir: &Path) -> Option<u32> {
    let path = dir.join(ENGINE_LOCK);
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .ok()?;
    match f.try_lock() {
        Ok(()) => None,
        Err(std::fs::TryLockError::WouldBlock) => {
            let mut s = String::new();
            let _ = f.read_to_string(&mut s);
            Some(s.trim().parse().unwrap_or(0))
        }
        Err(std::fs::TryLockError::Error(_)) => None,
    }
}

/// Opens `path` and locks it: None where another process holds it.
pub fn try_take(path: &Path) -> Result<Option<File>> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("{}", path.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// The engine on `dir` and `port`, as far as can be told from outside.
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// An engine owns `dir` and answers on `port` (its pid listens there).
    Serving { pid: u32, ready: bool },
    /// Nobody owns `dir`, and nothing listens on `port`.
    Stopped,
    /// Nobody owns `dir`; another AmpUp Memory engine (serving another directory) answers on `port`.
    OtherEngineOnPort { listener: Option<u32> },
    /// Nobody owns `dir`; a program that isn't AmpUp Memory holds `port`.
    OtherProgramOnPort { listener: Option<u32> },
    /// A process owns `dir` but doesn't serve it on `port`: an engine command run on the directory, an engine
    /// still starting, or one serving on another port.
    HeldNotServing { pid: u32, command: Option<String> },
}

pub fn state(dir: &Path, port: u16) -> State {
    let holder = lock_holder(dir);
    let answer = probe(port);
    let listening = match answer {
        Answer::Free => None,
        _ => listener(port),
    };
    match (holder, answer) {
        (Some(pid), Answer::Engine { ready })
            if pid != 0 && (listening == Some(pid) || listening.is_none()) =>
        {
            State::Serving { pid, ready }
        }
        (Some(pid), _) => State::HeldNotServing {
            pid,
            command: command_of(pid),
        },
        (None, Answer::Free) => State::Stopped,
        (None, Answer::Engine { .. }) => State::OtherEngineOnPort {
            listener: listening,
        },
        (None, Answer::Other) => State::OtherProgramOnPort {
            listener: listening,
        },
    }
}

/// `who` in words, for messages: `pid 123 (command)`.
pub fn who(pid: Option<u32>) -> String {
    match pid {
        Some(p) => match command_of(p) {
            Some(c) => format!("pid {p}: {c}"),
            None => format!("pid {p}"),
        },
        None => "`lsof -nP -iTCP:<port> -sTCP:LISTEN` shows which".into(),
    }
}

/// Starts the engine on `dir` and `port` in the background (this binary's `serve org <port> --local <dir>
/// --background --keyed-port <keyed>`, which returns once the engine is ready) in a clean environment (plus the browser origins
/// `dir`'s front.json allows, as [`crate::origins::ENV`]), and checks that the engine
/// now owns `dir`, listens on `port`, and on `keyed` (the port the front forwards to, which takes keys only). Returns
/// its pid. The caller holds the start lock.
pub fn start(dir: &Path, port: u16, keyed: u16) -> Result<u32> {
    let bin = std::env::current_exe().context("where this program is")?;
    let mut cmd = Command::new(&bin);
    clean_env(&mut cmd);
    // The browser origins (front.json `allowed_origins`) the engine lets reach its keyed port, read at each start.
    if let Some(v) = crate::origins::engine_value(dir) {
        cmd.env(crate::origins::ENV, v);
    }
    let out = cmd
        .args(["serve", "org", &port.to_string(), "--local"])
        .arg(dir)
        .arg("--background")
        .args(["--keyed-port", &keyed.to_string()])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("couldn't run {}", bin.display()))?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        bail!("the engine didn't start ({}):\n{}", out.status, said.trim());
    }
    // `--background` also exits 0 where any AmpUp Memory engine answers on the port, even one serving another
    // directory: what counts is who owns `dir` and listens on `port`.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match state(dir, port) {
            State::Serving { pid, .. } if listener(keyed) == Some(pid) => return Ok(pid),
            State::Serving { pid, .. } if Instant::now() > deadline => bail!(
                "the engine serves {} on port {port} (pid {pid}) but not its keyed port {keyed} ({}): stop it, \
                 free that port, and the front's keeper starts it again",
                dir.display(),
                who(listener(keyed))
            ),
            s if Instant::now() > deadline => bail!(
                "the engine said it started, but {}: {}\n{}",
                dir.display(),
                describe(&s, port),
                said.trim()
            ),
            _ => std::thread::sleep(Duration::from_millis(300)),
        }
    }
}

/// The engine service files the engine's own `service install` writes: a LaunchAgent (macOS) or a systemd user
/// unit (Linux). Read as files only: launchd and systemd are never asked.
pub fn service_files() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(h) = crate::files::home() {
        v.push(h.join("Library/LaunchAgents/ai.ampup.memory.plist"));
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|c| !c.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| h.join(".config"));
        v.push(config.join("systemd/user/ampup-memory.service"));
    }
    v
}

/// The engine's own background service file where it serves `dir`: such a service is restarted by launchd or
/// systemd when stopped, so this program never stops it.
pub fn service_for(dir: &Path) -> Option<PathBuf> {
    let d = dir.display().to_string();
    service_files().into_iter().find(|f| {
        std::fs::read_to_string(f).is_ok_and(|text| {
            text.contains(&d)
                || text
                    .split(['<', '>', ' ', '"', '\n', '='])
                    .filter(|t| t.starts_with('/'))
                    .any(|t| crate::files::canonical(Path::new(t)).is_ok_and(|c| c == dir))
        })
    })
}

/// `s` in words.
pub fn describe(s: &State, port: u16) -> String {
    match s {
        State::Serving { pid, ready: true } => {
            format!("serving on http://127.0.0.1:{port} (pid {pid}, ready)")
        }
        State::Serving { pid, ready: false } => {
            format!("starting on http://127.0.0.1:{port} (pid {pid}, still warming up)")
        }
        State::Stopped => "not running".into(),
        State::OtherEngineOnPort { listener } => format!(
            "not running; port {port} is taken by another AmpUp Memory engine serving another directory ({})",
            who(*listener)
        ),
        State::OtherProgramOnPort { listener } => format!(
            "not running; port {port} is taken by a program that isn't AmpUp Memory ({})",
            who(*listener)
        ),
        State::HeldNotServing { pid, command } => format!(
            "the data directory is held by pid {pid} ({}), which doesn't answer on port {port}",
            command.as_deref().unwrap_or("?")
        ),
    }
}

/// This program as the engine: personal mode runs the engine from the same binary (`serve --local`), in a process
/// of its own.
#[derive(Debug, Clone)]
pub struct Engine {
    pub bin: PathBuf,
    pub version: String,
}

/// This binary, the engine personal mode starts, and the version it prints.
pub fn this() -> Result<Engine> {
    let bin = std::env::current_exe().context("where this program is")?;
    let out = clean_env(&mut Command::new(&bin))
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("couldn't run {}", bin.display()))?;
    let version = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .last()
        .unwrap_or("")
        .to_string();
    Ok(Engine { bin, version })
}

/// The names (never the values) of the variables in a running process's environment: `ps -E` on macOS,
/// `/proc/<pid>/environ` on Linux. None where they can't be read.
pub fn env_names_of(pid: u32) -> Option<Vec<String>> {
    Some(env_of(pid)?.into_iter().map(|(k, _)| k).collect())
}

/// The value of one variable in a running process's environment, for a variable that holds no secret (the browser
/// origins the engine lets in): Some(None) where it isn't set, None where the environment can't be read. `ps -E`
/// splits on spaces, so a value with spaces reads as its first word.
pub fn env_value_of(pid: u32, name: &str) -> Option<Option<String>> {
    Some(
        env_of(pid)?
            .into_iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v),
    )
}

fn env_of(pid: u32) -> Option<Vec<(String, String)>> {
    if let Ok(raw) = std::fs::read(format!("/proc/{pid}/environ")) {
        return Some(
            raw.split(|b| *b == 0)
                .filter_map(|kv| {
                    let kv = String::from_utf8_lossy(kv);
                    kv.split_once('=')
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                })
                .filter(|(k, _)| !k.is_empty())
                .collect(),
        );
    }
    let cmd = command_of(pid)?;
    let out = Command::new(tool("ps"))
        .args(["-E", "-ww", "-o", "command=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let all = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // The environment follows the command line.
    let env = all.strip_prefix(cmd.as_str()).unwrap_or(&all);
    Some(
        env.split_whitespace()
            .filter_map(|t| t.split_once('='))
            .filter(|(k, _)| {
                !k.is_empty()
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && !k.starts_with(|c: char| c.is_ascii_digit())
            })
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

/// Takes `<dir>/autostart.lock`, which the client's session-start autostart also takes: while it is held here,
/// no session starts an engine on this directory. Waits for a start under way (up to `within`).
pub fn take_start_lock(dir: &Path, within: Duration) -> Result<File> {
    let path = dir.join(START_LOCK);
    let start = Instant::now();
    loop {
        if let Some(f) = try_take(&path)? {
            return Ok(f);
        }
        if start.elapsed() > within {
            bail!(
                "an engine start on {} has been under way for {}s ({} is held): try again in a minute",
                dir.display(),
                within.as_secs(),
                path.display()
            );
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// What can stop the engine that owns `dir`, or why nothing here should.
#[derive(Debug)]
pub struct Stoppable {
    pub pid: u32,
    /// The port it serves, from its command line.
    pub port: Option<u16>,
    /// Its keyed port (`--keyed-port P`), from its command line.
    pub keyed_port: Option<u16>,
}

/// The engine that owns `dir`, where personal mode may stop it: a plain `serve --local` process, not the engine's
/// launchd or systemd service, nor an engine command at work on the directory. None where nothing owns it.
pub fn stoppable(dir: &Path) -> Result<Option<Stoppable>> {
    let Some(pid) = lock_holder(dir) else {
        return Ok(None);
    };
    if let Some(f) = service_for(dir) {
        bail!(
            "{} is served by the engine's own background service ({}), which launchd or systemd restarts when it \
             stops, so it can't be stopped from here safely. Stop it with `ampup-memory service uninstall` (the data \
             stays), then run this again and `ampup-memory personal init` to serve it from here",
            dir.display(),
            f.display()
        );
    }
    if pid == 0 {
        bail!(
            "{} is in use by a process whose pid {} doesn't say: stop it, then try again",
            dir.display(),
            dir.join(ENGINE_LOCK).display()
        );
    }
    let command = command_of(pid).unwrap_or_default();
    let words: Vec<&str> = command.split_whitespace().collect();
    let serve_at = words.iter().position(|w| *w == "serve");
    if serve_at.is_none() || !words.contains(&"--local") {
        bail!(
            "{} is in use by pid {pid} ({}), an engine command at work on it, not a server: wait for it to finish, \
             then try again",
            dir.display(),
            if command.is_empty() { "?" } else { &command }
        );
    }
    // The directory after `--local`, where one is named, must be this one (a pid in a stale lock file may have
    // been reused). `--local` alone serves the default directory.
    let local_at = words.iter().position(|w| *w == "--local").unwrap_or(0);
    if let Some(named) = words.get(local_at + 1).filter(|w| !w.starts_with('-'))
        && !command.contains(&dir.display().to_string())
        && crate::files::canonical(Path::new(named)).ok().as_deref() != Some(dir)
    {
        bail!(
            "{} is locked by pid {pid}, which serves another directory ({command}): stop it, then try again",
            dir.display()
        );
    }
    // `serve [SCOPE] [PORT] ... --local DIR`: the port is the first number after `serve`, before any flag.
    let port = words[serve_at.unwrap_or(0) + 1..]
        .iter()
        .take_while(|w| !w.starts_with('-'))
        .find_map(|w| w.parse().ok());
    Ok(Some(Stoppable {
        pid,
        port,
        keyed_port: keyed_port_of(&command),
    }))
}

/// The `--keyed-port P` (or `--keyed-port=P`) on an engine's command line.
pub fn keyed_port_of(command: &str) -> Option<u16> {
    let words: Vec<&str> = command.split_whitespace().collect();
    words.iter().enumerate().find_map(|(i, w)| {
        if *w == "--keyed-port" {
            words.get(i + 1)?.parse().ok()
        } else {
            w.strip_prefix("--keyed-port=")?.parse().ok()
        }
    })
}

/// Stops the engine `s` (SIGTERM; it drains and finishes in-flight requests) and waits until `dir` is free.
/// Returns `dir`'s engine lock, held, so no engine opens the directory until it is dropped.
pub fn stop(dir: &Path, s: &Stoppable, within: Duration) -> Result<File> {
    let status = Command::new(tool("kill"))
        .args(["-TERM", &s.pid.to_string()])
        .stdin(Stdio::null())
        .status()
        .context("couldn't run kill")?;
    if !status.success() && lock_holder(dir).is_some() {
        bail!("couldn't signal pid {} to stop", s.pid);
    }
    let path = dir.join(ENGINE_LOCK);
    let start = Instant::now();
    loop {
        if let Some(f) = try_take(&path)? {
            return Ok(f);
        }
        if start.elapsed() > within {
            bail!(
                "the engine (pid {}) was asked to stop but hasn't after {}s: it may still be finishing requests. Nothing was \
                 archived or changed; once it is gone, `ampup-memory personal init` starts it again",
                s.pid,
                within.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// How long an engine may take to stop: it drains for 5 s and finishes in-flight requests for up to 60 s.
pub const STOP_WITHIN: Duration = Duration::from_secs(90);
/// How long to wait for someone else's engine start (the engine's own start waits up to 120 s).
pub const START_WAIT: Duration = Duration::from_secs(130);
