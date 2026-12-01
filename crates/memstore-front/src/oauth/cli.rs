//! `connect` (the pairing window, approved on the Mac with the browser's code) and `devices` (list, revoke, add a
//! laptop's key).

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Result, bail};

use super::check::{self, Url};
use super::store::{self, Laptop, Status, Window, now, random_hex};
use super::{keys, lifetimes};
use crate::files::setup;
use crate::{engine, front};

fn engine_answers(port: u16) -> Result<()> {
    match engine::probe(port) {
        engine::Answer::Engine { .. } => Ok(()),
        _ => bail!(
            "the engine doesn't answer on 127.0.0.1:{port}: start it (the front's keeper starts it when the front runs)"
        ),
    }
}

/// Who can reach the URL `connect` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// The internet: Tailscale Funnel, or an ACME name.
    Public,
    /// Devices on the person's tailnet (Tailscale serve).
    Tailnet,
    /// The home network, trusting the local CA.
    Local,
}

/// The URL to give apps: the front's Tailscale Funnel name, else its ACME name, else its Tailscale serve name
/// (tailnet only), else its local name (with its port unless 443). The ts.net name is asked of Tailscale now, else
/// the one front.json remembers.
fn server_url(dir: &Path) -> (String, Reach) {
    let c = front::load(dir).unwrap_or_default();
    let ts = c.tailscale.as_ref().map(|t| {
        let name = front::tailscale::current_name()
            .or_else(|| t.name.clone())
            .unwrap_or_else(|| "<this Mac's ts.net name>".into());
        (format!("https://{name}/mcp"), t.public())
    });
    if let Some((u, true)) = &ts {
        return (u.clone(), Reach::Public);
    }
    let port = c
        .listen()
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(443);
    let with_port = |host: String| {
        if port == 443 {
            host
        } else {
            format!("{host}:{port}")
        }
    };
    if let (front::TlsMode::Acme, Some(a)) = (c.tls(), &c.acme)
        && !a.identifier.is_empty()
    {
        let h = if a.identifier.contains(':') {
            format!("[{}]", a.identifier)
        } else {
            a.identifier.clone()
        };
        return (format!("https://{}/mcp", with_port(h)), Reach::Public);
    }
    if let Some((u, _)) = ts {
        return (u, Reach::Tailnet);
    }
    let host = format!(
        "{}.local",
        c.name.clone().unwrap_or_else(front::ca::local_name)
    );
    (format!("https://{}/mcp", with_port(host)), Reach::Local)
}

pub use crate::ConnectArgs;

/// Opens a pairing window, says what to paste into the app, and approves the request whose browser page shows the
/// code typed here (on stdin: a test pipes it). Closes the window on the first approval, on `q`, after five wrong
/// codes, when stdin ends, or when the time is up.
pub fn connect(a: ConnectArgs) -> Result<bool> {
    let (dir, port) = setup(a.dir.as_deref())?;
    engine_answers(port)?;
    let minutes = a.minutes.clamp(1, 60);
    // A cloud app this program has steps for (`other`: any app, named from its own name).
    let guide = a.app.as_deref().and_then(crate::apps::find);
    let app = match a.app.as_deref() {
        Some(_) if guide.is_some_and(|g| g.name == "other") => None,
        Some(n) => {
            let k = keys::key_name(n, 16);
            if k.is_empty() {
                bail!(
                    "--app {n}: give a name in letters and digits (claude, chatgpt, gemini, muse, ...)"
                );
            }
            Some(k)
        }
        None => None,
    };
    let t = now();
    let window = Window {
        id: random_hex(8),
        app: app.clone(),
        opened: t,
        expires: t + minutes * 60,
        pid: std::process::id(),
        registrations: 0,
        requests: 0,
        access_secs: a.access_minutes.map(|m| m * 60),
        refresh_secs: a.refresh_days.map(|d| d * 86400),
    };
    let wid = window.id.clone();
    let replaced = store::change(&dir, |s| {
        let had = s.open_window(t).is_some();
        // Requests from an earlier window can't be approved any more.
        for p in s.pending.values_mut() {
            if p.status == Status::Waiting {
                p.status = Status::Denied;
            }
        }
        s.window = Some(window);
        had
    })?;
    if replaced {
        println!("(another `connect` had a window open; this one replaces it)");
    }
    let _close = CloseWindow(dir.clone(), wid.clone());

    let (url, reach) = match &a.url {
        Some(u) => (u.clone(), Reach::Public),
        None => server_url(&dir),
    };
    let life = lifetimes(
        app.as_deref().unwrap_or("app"),
        window_secs(a.access_minutes, 60),
        window_secs(a.refresh_days, 86400),
    );
    println!(
        "Pairing window open for {minutes} minutes{}.",
        app.as_deref()
            .map(|a| format!(" ({a})"))
            .unwrap_or_default()
    );
    println!();
    println!("  In the app, add a custom connector (remote MCP server) with this URL:");
    println!();
    println!("      {url}");
    println!();
    match reach {
        Reach::Public => {}
        Reach::Tailnet => {
            println!(
                "  This is the Mac's Tailscale name, for your tailnet only (`front --tailscale serve`): your own devices \
                 running Tailscale reach it, cloud apps don't. For cloud apps make it public with \
                 `ampup-memory front --tailscale funnel`."
            );
            println!();
        }
        Reach::Local => {
            println!(
                "  This is the front's local name: apps on your home network reach it once they trust your local CA \
                 (`ampup-memory ca export`). Cloud apps need a public name: `ampup-memory front \
                 --tailscale funnel` (a ts.net name that follows the Mac between networks), `front --acme <domain or \
                 IP>`, or give it with --url."
            );
            println!();
        }
    }
    if front::running(&dir).is_none() {
        println!("  The front isn't running here: start it with `ampup-memory front`.");
        println!();
    }
    if let Some(g) = guide {
        crate::apps::guide(g, &url, &dir)?;
    }
    println!(
        "  When the app opens a browser page with a 6-digit code, type that code here to approve it. The app reads \
         your memory, and what it writes waits for your approval (`ampup-memory held list`), for {} at a time, renewed while \
         it keeps using it.",
        days(life.refresh)
    );
    println!("  Type q to close the window.");
    println!();

    let lines = stdin_lines();
    let mut announced: Vec<String> = Vec::new();
    let mut wrong = 0;
    let mut stdin_open = true;
    loop {
        let t = now();
        let s = store::read(&dir)?;
        let open = s
            .window
            .as_ref()
            .is_some_and(|w| w.id == wid && w.expires > t);
        if !open {
            println!("The pairing window closed; nothing was approved.");
            return Ok(false);
        }
        for (id, p) in s
            .pending
            .iter()
            .filter(|(_, p)| p.window == wid && p.status == Status::Waiting)
        {
            if !announced.contains(id) {
                announced.push(id.clone());
                let from = Url::parse(&p.client_id)
                    .filter(|_| p.client_id.starts_with("https://"))
                    .map(|u| format!(" (identified by {})", u.authority()))
                    .unwrap_or_default();
                let back = Url::parse(&p.redirect_uri)
                    .map(|u| u.authority())
                    .unwrap_or_default();
                println!(
                    "A request arrived: {}{from}, returning to {back}. Type the code its page shows:",
                    shown(&p.client_name)
                );
            }
        }
        if !stdin_open {
            println!("No more input: closing the pairing window.");
            return Ok(false);
        }
        match lines.recv_timeout(Duration::from_millis(300)) {
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stdin_open = false;
                continue;
            }
            Ok(line) => {
                let typed: String = line.chars().filter(|c| !c.is_whitespace()).collect();
                if typed.eq_ignore_ascii_case("q") {
                    println!("Closed; nothing was approved.");
                    return Ok(false);
                }
                if typed.is_empty() {
                    continue;
                }
                let approved = store::change(&dir, |s| {
                    let t = now();
                    let hit = s
                        .pending
                        .iter()
                        .find(|(_, p)| {
                            p.window == wid
                                && p.status == Status::Waiting
                                && p.expires > t
                                && p.code == typed
                        })
                        .map(|(k, _)| k.clone());
                    let hit = hit?;
                    for (k, p) in s.pending.iter_mut() {
                        if *k == hit {
                            p.status = Status::Approved;
                        } else if p.status == Status::Waiting {
                            p.status = Status::Denied;
                        }
                    }
                    s.window = None;
                    s.pending
                        .get(&hit)
                        .map(|p| (hit.clone(), shown(&p.client_name)))
                })?;
                match approved {
                    Some((req, name)) => {
                        println!(
                            "Approved {name}. The browser returns to the app, which finishes connecting..."
                        );
                        return Ok(wait_connected(&dir, &req));
                    }
                    None => {
                        wrong += 1;
                        if wrong >= 5 {
                            println!(
                                "Five codes that match no request: closing the pairing window."
                            );
                            return Ok(false);
                        }
                        println!(
                            "That code matches no waiting request: check the browser page and type it again."
                        );
                    }
                }
            }
        }
    }
}

/// What a client said about itself, safe to print here: no escape sequences or line breaks of its own.
fn shown(s: &str) -> String {
    check::display_text(s, 200)
}

/// A lifetime in words: whole days as days.
fn days(secs: u64) -> String {
    match secs / 86400 {
        1 if secs.is_multiple_of(86400) => "1 day".to_string(),
        n if secs.is_multiple_of(86400) => format!("{n} days"),
        _ => humantime::format_duration(Duration::from_secs(secs)).to_string(),
    }
}

fn window_secs(n: Option<u64>, unit: u64) -> Option<u64> {
    n.map(|n| n * unit)
}

/// Waits (two minutes at most) for the approved request's code to be redeemed, and says which device it became.
fn wait_connected(dir: &Path, request: &str) -> bool {
    for _ in 0..400 {
        if let Ok(s) = store::read(dir)
            && let Some(p) = s.pending.get(request)
        {
            if let Some(g) = p
                .grant
                .as_ref()
                .and_then(|g| s.grants.get(g).map(|x| (g, x)))
            {
                println!(
                    "Connected: {} ({}). It reads your memory with its own key; `ampup-memory devices revoke {}` \
                     disconnects it.",
                    g.0,
                    shown(&g.1.client_name),
                    g.0
                );
                return true;
            }
            if p.status == Status::Denied {
                println!("The request ran out of time before the app finished.");
                return false;
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    println!(
        "Approved, but the app hasn't finished connecting yet: `ampup-memory devices list` shows it once it has."
    );
    true
}

/// Lines typed on stdin, read on their own thread.
fn stdin_lines() -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });
    rx
}

/// Closes this `connect`'s window when it returns (or panics), unless another has replaced it.
struct CloseWindow(PathBuf, String);

impl Drop for CloseWindow {
    fn drop(&mut self) {
        let _ = store::change(&self.0, |s| {
            if s.window.as_ref().is_some_and(|w| w.id == self.1) {
                s.window = None;
            }
            for p in s.pending.values_mut() {
                if p.window == self.1 && p.status == Status::Waiting {
                    p.status = Status::Denied;
                }
            }
        });
    }
}

fn when(t: u64) -> String {
    humantime::format_rfc3339_seconds(std::time::UNIX_EPOCH + Duration::from_secs(t)).to_string()
}

/// `devices list`: connected apps (their engine key, when it expires, when they last refreshed) and laptop keys.
pub fn list(dir: Option<&Path>) -> Result<()> {
    let (dir, port) = setup(dir)?;
    let s = store::read(&dir)?;
    let t = now();
    let engine_keys = keys::names(port).ok();
    let held = keys::held_names(port).unwrap_or_default();
    if s.grants.is_empty() && s.laptops.is_empty() {
        println!(
            "No devices: connect an app with `ampup-memory connect`, or add a laptop with `devices add --laptop NAME`."
        );
        return Ok(());
    }
    if !s.grants.is_empty() {
        println!("Apps (OAuth):");
        for (name, g) in &s.grants {
            let state = match &g.revoked {
                Some(why) => format!("revoked: {why}"),
                None if g.key_expires <= t => "expired".to_string(),
                None => format!(
                    "active, key until {}, last refreshed {}",
                    when(g.key_expires),
                    g.last_refresh.map(when).unwrap_or_else(|| "never".into())
                ),
            };
            let left = g.revoked.is_some()
                && engine_keys
                    .as_ref()
                    .is_some_and(|k| k.contains(&g.engine_key));
            println!(
                "  {name}  {} ({})  {state}{}{}",
                shown(&g.client_name),
                shown(&g.client_id),
                match (g.revoked.is_none(), held.contains(&g.engine_key)) {
                    (false, _) => "",
                    (true, true) => ", writes held for approval",
                    // A key made before the engine held writes, or by an engine that doesn't: its writes are refused.
                    (true, false) => ", read only (writes refused)",
                },
                if left {
                    format!(
                        "  [engine key {} still there: `devices revoke {name}` removes it]",
                        g.engine_key
                    )
                } else {
                    String::new()
                }
            );
        }
    }
    if !s.laptops.is_empty() {
        println!("Laptops (device keys, read and write):");
        for (name, l) in &s.laptops {
            let state = if l.expires <= t {
                "expired".to_string()
            } else {
                format!("until {}", when(l.expires))
            };
            println!("  {name}  engine key {}  {state}", l.engine_key);
        }
    }
    if engine_keys.is_none() {
        println!(
            "(the engine doesn't answer, so whether each engine key is still there isn't shown)"
        );
    }
    Ok(())
}

/// `devices revoke NAME`: its tokens are gone at once (the front stops swapping them), then its engine key is
/// revoked. With the engine down, access through the front still ends; the key is listed as left over.
pub fn revoke(dir: Option<&Path>, name: &str) -> Result<()> {
    let (dir, port) = setup(dir)?;
    let found = store::change(&dir, |s| {
        if let Some(g) = s.grants.get(name) {
            let key = g.engine_key.clone();
            s.end_family(name, "revoked with `devices revoke`");
            return Some((key, true));
        }
        s.laptops.get(name).map(|l| (l.engine_key.clone(), false))
    })?;
    let Some((key, app)) = found else {
        bail!("no device {name}: `ampup-memory devices list` shows them");
    };
    if let Err(e) = keys::revoke(port, &key) {
        if app {
            println!(
                "{name}: its tokens no longer work; its engine key {key} is still there ({e:#}). Run this again once the engine runs."
            );
        } else {
            println!("{name}: couldn't revoke its engine key {key}: {e:#}");
        }
        return Err(e);
    }
    store::change(&dir, |s| {
        s.grants.remove(name);
        s.laptops.remove(name);
    })?;
    println!("Revoked {name}: its tokens and its engine key {key} no longer work.");
    Ok(())
}

/// `devices add --laptop NAME`: a writer key for one of the person's own laptops, printed once. Run again for the
/// same name, it makes a new key and revokes the old one (that is how a laptop key is renewed).
pub fn add_laptop(dir: Option<&Path>, name: &str, days: u64) -> Result<()> {
    let (dir, port) = setup(dir)?;
    engine_answers(port)?;
    let clean = keys::key_name(name, 24);
    if clean.is_empty() {
        bail!("--laptop {name}: give a name in letters and digits");
    }
    let days = days.clamp(1, 365);
    let t = now();
    let key_name = format!("laptop_{clean}_{}", random_hex(2));
    let secret = keys::new_secret();
    let expires = t + days * 86400;
    keys::create(port, &key_name, keys::Role::Writer, &secret, expires)?;
    let old = store::change(&dir, |s| {
        s.laptops
            .insert(
                clean.clone(),
                Laptop {
                    engine_key: key_name.clone(),
                    created: t,
                    expires,
                },
            )
            .map(|l| l.engine_key)
    })?;
    if let Some(old) = old
        && let Err(e) = keys::revoke(port, &old)
    {
        println!("(couldn't revoke the old key {old}: {e:#})");
    }
    let (url, _) = server_url(&dir);
    let base = url.trim_end_matches("/mcp");
    println!(
        "Laptop {clean}: a key that reads and writes your memory, until {} ({days} days).",
        when(expires)
    );
    println!();
    println!("  {secret}");
    println!();
    println!("It is shown only now. On the laptop, give the AmpUp Memory client:");
    println!();
    println!("  AMPUP_MEMORY_URL={base}");
    println!("  AMPUP_MEMORY_API_KEY={secret}");
    println!();
    println!(
        "Before it expires, run `ampup-memory devices add --laptop {clean}` again for a new key (the old one \
         is revoked then); `devices revoke {clean}` ends it now."
    );
    Ok(())
}
