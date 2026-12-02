//! The browser origins the engine lets reach its keyed port, for the AmpUp Memory browser extension.
//!
//! The engine refuses a request carrying an `Origin` it isn't told about (`AMPUP_MEMORY_ALLOWED_ORIGINS`, a
//! comma-separated list of exact origins), and a browser extension's requests always carry its own. The list is
//! kept in front.json (`allowed_origins`) and passed to the engine the front's keeper starts
//! ([`crate::engine::start`]). The engine reads it only when it starts.
//!
//! An allowed origin still needs a key: only the keyed port lets it in. The engine's own port (this machine's admin,
//! no key) refuses every origin that isn't a loopback address, whatever the list says; one that is (an https page on
//! localhost, 127.0.0.1 or ::1) it lets in once listed, so those are never accepted here.

use std::path::Path;

use anyhow::{Result, anyhow, bail};

use crate::front;

/// The engine's variable.
pub const ENV: &str = "AMPUP_MEMORY_ALLOWED_ORIGINS";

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
                    "ampup-memory front: front.json allowed_origins: left out {} (not an origin this server lets in)",
                    bad.join(", ")
                );
            }
            (!ok.is_empty()).then(|| ok.join(","))
        }
        Err(e) => {
            eprintln!("ampup-memory front: starting the engine without browser origins: {e:#}");
            None
        }
    }
}
