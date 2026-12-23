//! `origins`: the browser origins the engine lets reach its keyed port, for the AmpUp Memory browser extension.
//!
//! The engine refuses a request carrying an `Origin` it isn't told about (`AMPUP_MEMORY_ALLOWED_ORIGINS`, a
//! comma-separated list of exact origins), and a browser extension's requests always carry its own. The list is
//! kept in front.json (`allowed_origins`) and passed to every engine started from here ([`engine::start`]: `init`,
//! the front's keeper, `backup`, `import`). The engine reads it only when it starts, so a change restarts a running
//! engine the way `init` does.
//!
//! An allowed origin still needs a key: only the keyed port lets it in. The engine's own port (this machine's admin,
//! no key) refuses every origin that isn't a loopback address, whatever the list says; one that is (an https page on
//! localhost, 127.0.0.1 or ::1) it lets in once listed, so those are never accepted here.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};

use crate::engine::{self, State};
use crate::{files, front};

/// The engine's variable.
pub const ENV: &str = memstore_client::settings::ALLOWED_ORIGINS.name;

const SHAPES: &str = "chrome-extension://<the extension's id: 32 letters a to p>, moz-extension://<its UUID>, or \
                      https://<host>[:port]";

/// `raw` as the origin a browser sends (`Origin` is matched exactly): lowercase, no trailing slash, no default
/// port. Only an extension's origin or an https one: chrome-extension://<32 letters a-p>, moz-extension://<UUID>,
/// https://<host>[:<port>].
pub fn normalize(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("an empty origin: give {SHAPES}");
    }
    if s.chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == ',')
    {
        bail!("{s:?} isn't one origin (it has a space or a comma): give {SHAPES}");
    }
    let s = s.strip_suffix('/').unwrap_or(s).to_ascii_lowercase();
    if let Some(id) = s.strip_prefix("chrome-extension://") {
        if id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b)) {
            return Ok(s);
        }
        bail!(
            "{s} isn't a Chrome extension's origin: it is chrome-extension://<the id chrome://extensions shows, 32 \
             letters a to p>"
        );
    }
    if let Some(id) = s.strip_prefix("moz-extension://") {
        let groups: Vec<&str> = id.split('-').collect();
        let lens = [8, 4, 4, 4, 12];
        if groups.len() == 5
            && groups
                .iter()
                .zip(lens)
                .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Ok(s);
        }
        bail!(
            "{s} isn't a Firefox extension's origin: it is moz-extension://<the Internal UUID \
             about:debugging#/runtime/this-firefox shows, like 0f1e2d3c-4b5a-6978-8a9b-0c1d2e3f4a5b>"
        );
    }
    if let Some(rest) = s.strip_prefix("https://") {
        return https(rest)
            .map_err(|why| anyhow!("{s} isn't an https origin this server lets in: {why}"));
    }
    bail!("{s} isn't an origin this server lets in: give {SHAPES}");
}

/// Why a loopback https origin is refused: the engine's own port (this machine's admin, no key) lets in a page whose
/// origin is a loopback address once it is allowed, so a local web server's page would get admin.
const LOOPBACK: &str = "a page on this machine (localhost, 127.0.0.1, ::1): allowed, it would reach the engine's own \
                        port, which is this machine's admin, without a key";

/// `host[:port]` of an https origin, normalized. Never a loopback host: see [`LOOPBACK`].
fn https(rest: &str) -> std::result::Result<String, &'static str> {
    if rest.contains(['/', '?', '#', '@', '\\']) {
        return Err("give https://<host>[:port], with no path, query or user");
    }
    let (host, port) = match rest.strip_prefix('[') {
        Some(v6) => {
            let (addr, after) = v6.split_once(']').ok_or("an unclosed [")?;
            let ip = addr
                .parse::<std::net::Ipv6Addr>()
                .map_err(|_| "not an IPv6 address")?;
            if ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()) {
                return Err(LOOPBACK);
            }
            let port = match after {
                "" => None,
                p => Some(p.strip_prefix(':').ok_or("junk after the address")?),
            };
            // As a browser writes it: compressed.
            (format!("[{ip}]"), port)
        }
        None => {
            let (host, port) = match rest.split_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (rest, None),
            };
            let name_ok = host.len() <= 253
                && host.split('.').all(|l| {
                    !l.is_empty()
                        && l.len() <= 63
                        && !l.starts_with('-')
                        && !l.ends_with('-')
                        && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                });
            let v4 = host.parse::<std::net::Ipv4Addr>().ok();
            if !name_ok && v4.is_none() {
                return Err("not a host name (an international name goes as its xn-- form)");
            }
            if host == "localhost"
                || host.ends_with(".localhost")
                || v4.is_some_and(|ip| ip.is_loopback())
            {
                return Err(LOOPBACK);
            }
            (host.to_string(), port)
        }
    };
    match port {
        None => Ok(format!("https://{host}")),
        Some(p) => match p.parse::<u16>() {
            Ok(0) | Err(_) => Err("not a port"),
            // A browser leaves the default port out of `Origin`.
            Ok(443) => Ok(format!("https://{host}")),
            Ok(n) => Ok(format!("https://{host}:{n}")),
        },
    }
}

/// front.json's origins: those that are origins (normalized), and those that aren't (as written), which are never
/// passed to the engine.
pub fn saved(dir: &Path) -> Result<(Vec<String>, Vec<String>)> {
    let c = front::load(dir)?;
    let (mut ok, mut bad) = (Vec::new(), Vec::new());
    for o in c.allowed_origins {
        match normalize(&o) {
            Ok(n) if !ok.contains(&n) => ok.push(n),
            Ok(_) => {}
            Err(_) => bad.push(o),
        }
    }
    Ok((ok, bad))
}

/// What to start the engine with: front.json's origins, comma-separated; None where there are none. An unreadable
/// front.json, or an entry that isn't an origin, is said on stderr and left out: the engine still starts.
pub fn engine_value(dir: &Path) -> Option<String> {
    match saved(dir) {
        Ok((ok, bad)) => {
            if !bad.is_empty() {
                eprintln!(
                    "ampup-memory personal: front.json allowed_origins: left out {} (not an origin this server lets in; `ampup-memory personal \
                     origins remove <it>`)",
                    bad.join(", ")
                );
            }
            (!ok.is_empty()).then(|| ok.join(","))
        }
        Err(e) => {
            eprintln!("ampup-memory personal: starting the engine without browser origins: {e:#}");
            None
        }
    }
}

/// The origins the running engine `pid` lets in (empty where none); None where its environment can't be read.
pub fn running(pid: u32) -> Option<Vec<String>> {
    let v = engine::env_value_of(pid, ENV)?;
    Some(
        v.unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|o| !o.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

/// Whether the running engine `pid` lets in other origins than front.json names: None where that can't be told.
pub fn stale(dir: &Path, pid: u32) -> Option<bool> {
    let (want, _) = saved(dir).ok()?;
    let have = running(pid)?;
    Some(want.iter().collect::<BTreeSet<_>>() != have.iter().collect::<BTreeSet<_>>())
}

/// The origins, and whether the engine `serving` (its pid, where it serves) lets them in, in words.
pub fn words(dir: &Path, serving: Option<u32>) -> String {
    let (ok, bad) = match saved(dir) {
        Ok(v) => v,
        Err(e) => return format!("{e:#}"),
    };
    let mut s = if ok.is_empty() {
        "none (a browser extension needs `ampup-memory personal origins add <its origin>`)"
            .to_string()
    } else {
        ok.join(", ")
    };
    match serving.map(|pid| (pid, stale(dir, pid))) {
        Some((_, Some(false))) if !ok.is_empty() => s += " (the engine lets them in)",
        Some((pid, Some(true))) => {
            s += &format!(
                "; the running engine (pid {pid}) lets in {}: `ampup-memory personal init` restarts it with these",
                match running(pid).unwrap_or_default() {
                    v if v.is_empty() => "none".to_string(),
                    v => v.join(", "),
                }
            )
        }
        Some((_, None)) => s += " (couldn't read what the running engine lets in)",
        None if !ok.is_empty() => s += " (the engine starts with them)",
        _ => {}
    }
    if !bad.is_empty() {
        s += &format!(
            "; left out (not origins this server lets in): {}",
            bad.join(", ")
        );
    }
    s
}

fn data_dir(dir: Option<&Path>) -> Result<std::path::PathBuf> {
    let dir = files::resolve_dir(dir)?;
    if !dir.is_dir() {
        bail!(
            "{} doesn't exist: run `ampup-memory personal init` first",
            dir.display()
        );
    }
    Ok(dir)
}

/// `origins list`.
pub fn list(dir: Option<&Path>) -> Result<()> {
    let dir = files::resolve_dir(dir)?;
    let port = files::read_personal(&dir)
        .as_ref()
        .and_then(files::personal_port)
        .unwrap_or(files::DEFAULT_PORT);
    let (ok, bad) = saved(&dir)?;
    let serving = match engine::state(&dir, port) {
        State::Serving { pid, .. } => Some(pid),
        _ => None,
    };
    let have = serving.and_then(running);
    if ok.is_empty() && bad.is_empty() {
        println!(
            "No browser origins are allowed ({}): no browser extension reaches the engine. Add one with \
             `ampup-memory personal origins add <origin>`.",
            front::config_path(&dir).display()
        );
    }
    for o in &ok {
        let state = match (&have, serving) {
            (Some(h), _) if h.contains(o) => "the engine lets it in",
            (Some(_), Some(_)) => {
                "the running engine doesn't yet: `ampup-memory personal init` restarts it"
            }
            (None, Some(_)) => "couldn't read what the running engine lets in",
            _ => "the engine starts with it",
        };
        println!("{o}  ({state})");
    }
    for o in &bad {
        println!(
            "{o}  (left out: not an origin this server lets in; `ampup-memory personal origins remove '{o}'`)"
        );
    }
    if let Some(h) = &have {
        let extra: Vec<&String> = h.iter().filter(|o| !ok.contains(o)).collect();
        if !extra.is_empty() {
            println!(
                "The running engine also lets in {}, no longer in {}: `ampup-memory personal init` restarts it \
                 without them",
                extra
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                front::config_path(&dir).display()
            );
        }
    }
    Ok(())
}

/// `origins add`.
pub fn add(dir: Option<&Path>, origin: &str) -> Result<()> {
    let o = normalize(origin)?;
    let dir = data_dir(dir)?;
    let mut c = front::load(&dir)?;
    if c.allowed_origins
        .iter()
        .any(|a| normalize(a).ok().as_deref() == Some(o.as_str()))
    {
        println!(
            "{o} is already allowed ({})",
            front::config_path(&dir).display()
        );
    } else {
        c.allowed_origins.push(o.clone());
        front::save(&dir, &c)?;
        println!(
            "allowed {o}: saved in {} (with a key, it reaches the engine's keyed port)",
            front::config_path(&dir).display()
        );
    }
    apply(&dir)
}

/// `origins remove`. Takes an entry as written too, so one that isn't an origin can be removed.
pub fn remove(dir: Option<&Path>, origin: &str) -> Result<()> {
    let dir = data_dir(dir)?;
    let want = normalize(origin).ok();
    let mut c = front::load(&dir)?;
    let before = c.allowed_origins.len();
    c.allowed_origins
        .retain(|a| a.trim() != origin.trim() && (want.is_none() || normalize(a).ok() != want));
    if c.allowed_origins.len() == before {
        bail!(
            "{} isn't allowed: `ampup-memory personal origins list` shows what is",
            want.as_deref().unwrap_or(origin.trim())
        );
    }
    front::save(&dir, &c)?;
    println!(
        "removed {}: saved in {}",
        want.as_deref().unwrap_or(origin.trim()),
        front::config_path(&dir).display()
    );
    apply(&dir)
}

/// After a change: the engine reads the origins only when it starts, so a running engine that lets in others is
/// restarted the way `init` restarts it (under the start lock, stopped with SIGTERM so it drains, started in the
/// clean environment with the same ports). One that can't be stopped from here is left, with what to do.
fn apply(dir: &Path) -> Result<()> {
    let Some(personal) = files::read_personal(dir) else {
        println!(
            "Personal mode isn't set up in {}: `ampup-memory personal init` starts the engine with these.",
            dir.display()
        );
        return Ok(());
    };
    let port = files::personal_port(&personal).unwrap_or(files::DEFAULT_PORT);
    // No session's autostart, backup or front's keeper starts or stops the engine meanwhile.
    let _lock = engine::take_start_lock(dir, engine::START_WAIT)?;
    match engine::state(dir, port) {
        State::Serving { pid, .. } => {
            if stale(dir, pid) == Some(false) {
                println!("The running engine (pid {pid}) already lets in exactly these.");
                return Ok(());
            }
            let s = match engine::stoppable(dir) {
                Ok(Some(s)) => s,
                Ok(None) => {
                    println!(
                        "The engine stopped meanwhile: it starts with these (`ampup-memory personal init`, or the \
                         front's keeper)."
                    );
                    return Ok(());
                }
                Err(e) => {
                    println!(
                        "The engine reads these only when it starts, and it can't be restarted from here: {e:#}"
                    );
                    return Ok(());
                }
            };
            let keyed = front::keyed_port(dir, port);
            println!(
                "restarting the engine (pid {}) so it lets in these (it reads them only when it starts)…",
                s.pid
            );
            drop(engine::stop(dir, &s, engine::STOP_WITHIN)?);
            let pid = engine::start(dir, port, keyed).context(
                "the engine didn't start again: run `ampup-memory personal init` (the origins are saved)",
            )?;
            println!(
                "The engine is serving again on port {port}, keyed port {keyed} (pid {pid}), with these."
            );
        }
        State::Stopped => println!(
            "The engine isn't running: it starts with these (`ampup-memory personal init`, or the front's keeper)."
        ),
        st => println!(
            "The engine reads these when it starts; it isn't serving here now ({}): run `ampup-memory personal \
             init` once that is sorted.",
            engine::describe(&st, port)
        ),
    }
    Ok(())
}
