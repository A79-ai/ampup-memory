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

use crate::files::ENGINE_LOCK;

/// The only variables an engine started from here gets from this environment, besides [`ENGINE_SETTINGS`]:
/// where home is, what runs, the locale, and who you are and where Claude Code and Codex keep their sign-in (a
/// model run through either finds it by these). Never a key.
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
    ) || name.starts_with("LC_")
}

/// Set on every engine run from here: embeddings computed on this machine, no telemetry.
pub const ENGINE_SETTINGS: &[(&str, &str)] = &[
    ("AMPUP_MEMORY_EMBED", "local"),
    ("AMPUP_MEMORY_TELEMETRY", "off"),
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
