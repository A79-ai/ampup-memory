//! `status` (how it is) and `doctor` (status plus checks, each with a fix).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Result;
use memstore_client::settings;

use crate::engine::{self, State};
use crate::{files, front, origins};

/// What status and doctor both read.
struct Seen {
    dir: PathBuf,
    personal: Option<serde_json::Map<String, serde_json::Value>>,
    port: u16,
    state: Option<State>,
    engine: Result<engine::Engine, String>,
}

fn look(dir: Option<&Path>) -> Result<Seen> {
    let dir = files::resolve_dir(dir)?;
    let personal = files::read_personal(&dir);
    let port = personal
        .as_ref()
        .and_then(files::personal_port)
        .unwrap_or(files::DEFAULT_PORT);
    // Without personal.json nothing is probed: the port would be a guess.
    let state = personal.as_ref().map(|_| engine::state(&dir, port));
    let engine = engine::this().map_err(|e| format!("{e:#}"));
    Ok(Seen {
        dir,
        personal,
        port,
        state,
        engine,
    })
}

fn print_status(s: &Seen) {
    println!("AmpUp Memory personal server: {}", s.dir.display());
    match &s.personal {
        None => {
            println!(
                "  personal mode   off: no {} (run `ampup-memory personal init`)",
                s.dir.join(files::PERSONAL_FILE).display()
            );
        }
        Some(p) => println!(
            "  personal mode   on ({}{})",
            s.dir.join(files::PERSONAL_FILE).display(),
            p.get("created")
                .and_then(|c| c.as_str())
                .map(|c| format!(", since {c}"))
                .unwrap_or_default()
        ),
    }
    if s.personal.is_some() {
        println!("  port            {}", s.port);
    }
    match &s.state {
        Some(st) => println!("  engine          {}", engine::describe(st, s.port)),
        None => println!("  engine          not checked (personal mode is off)"),
    }
    if s.personal.is_some() {
        println!("  keyed port      {}", keyed_words(s));
        let serving = match &s.state {
            Some(State::Serving { pid, .. }) => Some(*pid),
            _ => None,
        };
        println!("  browser origins {}", origins::words(&s.dir, serving));
        for l in front_lines(&s.dir) {
            println!("  {l}");
        }
    }
    match &s.engine {
        Ok(e) => println!("  engine version  {} ({})", e.version, e.bin.display()),
        Err(e) => println!("  engine version  ? ({e})"),
    }
    println!(
        "  model           {}",
        files::model_words(&s.dir).unwrap_or_else(|| "none saved".into())
    );
    println!(
        "  data            {}",
        if s.dir.exists() {
            files::human_bytes(files::dir_size(&s.dir))
        } else {
            "doesn't exist".into()
        }
    );
    match files::last_backup(&s.dir) {
        Some((path, at, bytes)) => println!(
            "  last backup     {at} ({}), {} ({})",
            files::age(&at).unwrap_or_default(),
            path,
            files::human_bytes(bytes)
        ),
        None => println!("  last backup     never (`ampup-memory personal backup`)"),
    }
}

/// The engine's keyed port, and who listens there.
fn keyed_words(s: &Seen) -> String {
    let keyed = front::keyed_port(&s.dir, s.port);
    let engine_pid = match &s.state {
        Some(State::Serving { pid, .. }) => Some(*pid),
        _ => None,
    };
    match (engine::listener(keyed), engine_pid) {
        (Some(l), Some(e)) if l == e => {
            format!("{keyed} (the engine's, keys only; the front forwards there)")
        }
        (Some(l), _) => format!(
            "{keyed}: held by another program ({})",
            engine::who(Some(l))
        ),
        (None, _) => format!("{keyed}: nothing listens (the engine isn't serving it)"),
    }
}

/// The front: its settings, whether it runs, its certificate.
fn front_lines(dir: &Path) -> Vec<String> {
    let mut v = Vec::new();
    let c = match front::load(dir) {
        Ok(c) => c,
        Err(e) => return vec![format!("front           {e:#}")],
    };
    let mode = match c.tls() {
        front::TlsMode::LocalCa => format!(
            "local CA, {}.local{}",
            c.name.clone().unwrap_or_else(front::ca::local_name),
            if front::ca::exists(dir) {
                ""
            } else {
                " (no CA yet: `ampup-memory ca init`)"
            }
        ),
        front::TlsMode::Acme => format!(
            "ACME, {} from {}",
            c.acme
                .as_ref()
                .map(|a| a.identifier.as_str())
                .unwrap_or("?"),
            c.acme
                .as_ref()
                .map(|a| a.directory())
                .unwrap_or(front::LETS_ENCRYPT)
        ),
    };
    let state = match front::running(dir) {
        Some(pid) => format!("running (pid {pid})"),
        None => "not running".into(),
    };
    if c.tailscale.is_some() && !c.tls_ready(dir) {
        v.push(format!(
            "front           {state}, Tailscale only (no local CA or ACME, so nothing on {})",
            c.listen()
        ));
    } else {
        v.push(format!(
            "front           {state} on {} ({mode})",
            c.listen()
        ));
    }
    if let Some(t) = &c.tailscale {
        v.push(format!("tailscale       {}", tailscale_words(t)));
    }
    let cert = match c.tls() {
        front::TlsMode::LocalCa => dir.join("front/local/leaf.pem"),
        front::TlsMode::Acme => front::acme::cert_path(dir),
    };
    if let Ok(info) = std::fs::read_to_string(&cert)
        .map_err(anyhow::Error::from)
        .and_then(|p| front::listen::cert_info(&p))
    {
        let left = info
            .not_after
            .duration_since(std::time::SystemTime::now())
            .map(|d| format!("{} left", span(d)))
            .unwrap_or_else(|_| "EXPIRED".into());
        v.push(format!(
            "certificate     {} until {} ({left})",
            info.names.join(", "),
            humantime::format_rfc3339_seconds(info.not_after)
        ));
    }
    if c.tls() == front::TlsMode::Acme {
        let st: serde_json::Value = std::fs::read_to_string(front::acme::state_path(dir))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        if let Some(r) = st["renew_at"].as_str() {
            v.push(format!("renews          at {r}"));
        }
        if let Some(e) = st["last_error"].as_str() {
            v.push(format!(
                "last ACME error {} ({e})",
                st["last_error_at"].as_str().unwrap_or("?")
            ));
        }
    }
    v
}

/// The Tailscale mode, its URL, and whether its mapping is live.
fn tailscale_words(t: &front::tailscale::Config) -> String {
    use front::tailscale::Mapping;
    let seen = front::tailscale::look(t);
    let url = seen
        .name
        .as_deref()
        .map(|n| format!("https://{n}"))
        .unwrap_or_else(|| "(name unknown)".into());
    let live = match (&seen.ready, &seen.mapping) {
        (Err(p), _) => format!("not ready: {}", p.why),
        (Ok(()), Some(Mapping::Ours { funnel })) if *funnel == t.public() => "mapping live".into(),
        (Ok(()), Some(Mapping::Ours { funnel })) => format!(
            "mapping set, but {} (`ampup-memory front --tailscale {}` fixes it)",
            if *funnel { "public" } else { "tailnet only" },
            t.mode.name()
        ),
        (Ok(()), Some(Mapping::Missing)) => "no mapping (the front sets it when it starts)".into(),
        (Ok(()), Some(Mapping::Theirs(w))) => format!("port 443 isn't this program's: {w}"),
        (Ok(()), None) => "mapping unknown (`tailscale funnel status` failed)".into(),
    };
    format!(
        "{} ({}): {url} -> {}, {live}",
        t.mode.name(),
        if t.public() { "public" } else { "tailnet only" },
        t.target()
    )
}

pub fn status(dir: Option<&Path>) -> Result<()> {
    let s = look(dir)?;
    print_status(&s);
    Ok(())
}

#[derive(PartialEq, PartialOrd, Clone, Copy)]
enum Level {
    Ok,
    Warn,
    Fail,
}

struct Checks {
    worst: Level,
}

impl Checks {
    fn add(&mut self, level: Level, what: &str, said: String, fix: Option<String>) {
        let tag = match level {
            Level::Ok => "ok  ",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        };
        println!("  [{tag}] {what}: {said}");
        if let Some(f) = fix.filter(|_| level != Level::Ok) {
            println!("         fix: {f}");
        }
        if level > self.worst {
            self.worst = level;
        }
    }
}

/// The variables an engine started by this program may have: what [`engine::clean_env`] passes, and what the
/// engine and the OS add themselves.
fn expected_var(name: &str) -> bool {
    engine::passed(name)
        || matches!(
            name,
            // The browser origins the person allowed (`origins`).
            origins::ENV
            // The engine's own: its I/O pool.
            | "LANCE_IO_CORE_RESERVATION"
            // macOS adds it to every process.
            | "__CF_USER_TEXT_ENCODING"
        )
        || name == settings::EMBED.name
        || name == settings::TELEMETRY.name
        || name == settings::LOG_FILE.name
}

/// Variables that make the engine send something somewhere.
fn phones_home(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    n == "SENTRY_DSN"
        || n == settings::DEPLOYMENT_CREDENTIAL.name
        || n.ends_with("_API_KEY")
        || n.ends_with("_TOKEN")
        || n.ends_with("_SECRET")
        || n.contains("CREDENTIAL")
}

pub fn doctor(dir: Option<&Path>) -> Result<bool> {
    let s = look(dir)?;
    print_status(&s);
    println!("\nChecks:");
    let mut c = Checks { worst: Level::Ok };
    let init = "ampup-memory personal init".to_string();

    match &s.personal {
        Some(_) => c.add(Level::Ok, "personal mode", "on".into(), None),
        None => c.add(
            Level::Fail,
            "personal mode",
            format!("no {}", s.dir.join(files::PERSONAL_FILE).display()),
            Some(init.clone()),
        ),
    }

    match &s.engine {
        Ok(e) => c.add(
            Level::Ok,
            "engine binary",
            format!("{} {}", e.bin.display(), e.version),
            None,
        ),
        Err(e) => c.add(
            Level::Fail,
            "engine binary",
            e.clone(),
            Some("reinstall AmpUp Memory (the installer)".into()),
        ),
    }

    match files::model_provider(&s.dir) {
        None => c.add(
            Level::Fail,
            "model",
            "none saved in llm.json".into(),
            Some(format!(
                "{init} --model off|ollama|gemini|claude|codex|openrouter|openai|anthropic"
            )),
        ),
        Some(p) if p == "off" => c.add(
            Level::Warn,
            "model",
            "off: memory is kept and searched, nothing is learned".into(),
            Some(format!(
                "{init} --model ollama (local), --model claude|codex (the CLI you are signed in to), or --model \
                 gemini|openrouter|openai|anthropic (with its key in your shell)"
            )),
        ),
        Some(p) if p == "ollama" => {
            let up = std::net::TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], 11434)),
                std::time::Duration::from_millis(500),
            )
            .is_ok();
            c.add(
                if up { Level::Ok } else { Level::Warn },
                "model",
                format!(
                    "ollama{}",
                    if up {
                        ""
                    } else {
                        " (nothing answers at 127.0.0.1:11434; ignore if llm.json names another URL)"
                    }
                ),
                Some("start Ollama (`ollama serve`) and `ollama pull <model>`".into()),
            )
        }
        Some(p) if p == "command" => {
            let words = files::model_words(&s.dir).unwrap_or(p);
            let cli = files::model_command(&s.dir);
            // A CLI saved by its path must still be there; a command line is run as it is.
            let found = cli.as_deref().is_none_or(|c| {
                let p = std::path::Path::new(c);
                !p.is_absolute() || p.is_file()
            });
            c.add(
                if found { Level::Ok } else { Level::Fail },
                "model",
                if found {
                    words
                } else {
                    format!("{words}: not found there")
                },
                Some(format!(
                    "install it again, or run {init} --model claude|codex from a shell where it is on the PATH"
                )),
            )
        }
        Some(_) => c.add(
            Level::Ok,
            "model",
            files::model_words(&s.dir).unwrap_or_default(),
            None,
        ),
    }

    let fix_port = format!(
        "free port {} (`lsof -nP -iTCP:{} -sTCP:LISTEN`), or move: {init} --port <another>",
        s.port, s.port
    );
    match &s.state {
        None => {}
        Some(State::Serving { pid, ready }) => {
            c.add(
                if *ready { Level::Ok } else { Level::Warn },
                "engine",
                engine::describe(
                    &State::Serving {
                        pid: *pid,
                        ready: *ready,
                    },
                    s.port,
                ),
                Some("wait for it to warm up; `tail <dir>/logs/serve.log` says how it goes".into()),
            );
            check_env(&mut c, *pid);
        }
        Some(st @ State::Stopped) => c.add(
            Level::Fail,
            "engine",
            engine::describe(st, s.port),
            Some(match front::running(&s.dir) {
                Some(_) => format!(
                    "the front (`ampup-memory front`) starts it within seconds; if it doesn't, its log (<dir>/logs/front.log) \
                     says why, or {init}"
                ),
                None => format!(
                    "{init} (starts it); the front (`ampup-memory front`) keeps it serving after that"
                ),
            }),
        ),
        Some(st @ (State::OtherEngineOnPort { .. } | State::OtherProgramOnPort { .. })) => c.add(
            Level::Fail,
            "port",
            engine::describe(st, s.port),
            Some(fix_port),
        ),
        Some(st @ State::HeldNotServing { .. }) => c.add(
            Level::Fail,
            "engine",
            engine::describe(st, s.port),
            Some(format!(
                "if it is an engine command, wait for it; otherwise stop that process, then {init}"
            )),
        ),
    }

    if s.personal.is_some() {
        check_front(&mut c, &s);
        check_origins(&mut c, &s);
    }

    if let Some(f) = engine::service_for(&s.dir) {
        c.add(
            Level::Warn,
            "engine service",
            format!(
                "the engine's own background service ({}) also serves this directory, with the environment it \
                 was installed from; backups can't stop it",
                f.display()
            ),
            Some(format!("`ampup-memory service uninstall` (the data stays), then {init}")),
        );
    }

    check_sleep(&mut c);
    check_disk(&mut c, &s.dir);

    match files::last_backup(&s.dir) {
        Some((_, at, _)) if files::age_secs(&at).is_some_and(|a| a > 7 * 86_400) => c.add(
            Level::Warn,
            "backup",
            format!("the last one is {}", files::age(&at).unwrap_or_default()),
            Some("ampup-memory personal backup".into()),
        ),
        Some((_, at, _)) => c.add(
            Level::Ok,
            "backup",
            format!("last {}", files::age(&at).unwrap_or(at)),
            None,
        ),
        None if s.personal.is_some() => c.add(
            Level::Warn,
            "backup",
            "none yet".into(),
            Some("ampup-memory personal backup".into()),
        ),
        None => {}
    }

    println!(
        "\n{}",
        match c.worst {
            Level::Ok => "All good.",
            Level::Warn => "Works, with warnings above.",
            Level::Fail => "Something needs fixing: see FAIL above.",
        }
    );
    Ok(c.worst != Level::Fail)
}

/// A duration in words: minutes under two hours, hours under four days, else days.
fn span(d: std::time::Duration) -> String {
    match d.as_secs() {
        s if s < 7200 => format!("{} min", s / 60),
        s if s < 4 * 86_400 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

/// The keyed port is the engine's; the front is set up, running, and has a certificate with time left.
fn check_front(c: &mut Checks, s: &Seen) {
    let init = "ampup-memory personal init".to_string();
    let keyed = front::keyed_port(&s.dir, s.port);
    if let Some(State::Serving { pid, .. }) = &s.state {
        match engine::listener(keyed) {
            Some(l) if l == *pid => c.add(
                Level::Ok,
                "keyed port",
                format!("{keyed}, the engine's (keys only)"),
                None,
            ),
            other => c.add(
                Level::Fail,
                "keyed port",
                match other {
                    Some(l) => format!(
                        "{keyed} is held by another program ({})",
                        engine::who(Some(l))
                    ),
                    None => format!(
                        "the engine doesn't serve {keyed}: the front has nowhere to forward"
                    ),
                },
                Some(format!("{init} (restarts the engine with --keyed-port)")),
            ),
        }
    }
    let Ok(fc) = front::load(&s.dir) else {
        c.add(
            Level::Fail,
            "front",
            format!("{} is unreadable", front::config_path(&s.dir).display()),
            Some("fix or remove it, then `ampup-memory personal init`".into()),
        );
        return;
    };
    if let Some(t) = &fc.tailscale {
        check_tailscale(c, s, t);
    }
    if fc.tailscale.is_none() && fc.tls() == front::TlsMode::LocalCa && !front::ca::exists(&s.dir) {
        c.add(
            Level::Warn,
            "front",
            "no local CA, ACME certificate or Tailscale set up: other devices can't reach the memory".into(),
            Some(
                "ampup-memory ca init (home network), ampup-memory front --tailscale funnel, or \
                 ampup-memory front --acme <domain or IP>"
                    .into(),
            ),
        );
        return;
    }
    match front::running(&s.dir) {
        Some(pid) => c.add(
            Level::Ok,
            "front",
            format!("running (pid {pid}) on {}", fc.listen()),
            None,
        ),
        None => c.add(
            Level::Warn,
            "front",
            format!("not running (set up for {})", fc.listen()),
            Some(
                "ampup-memory front (or `ampup-memory front --install` for a launchd agent)".into(),
            ),
        ),
    }
    let cert = match fc.tls() {
        front::TlsMode::LocalCa => s.dir.join("front/local/leaf.pem"),
        front::TlsMode::Acme => front::acme::cert_path(&s.dir),
    };
    if let Ok(info) = std::fs::read_to_string(&cert)
        .map_err(anyhow::Error::from)
        .and_then(|p| front::listen::cert_info(&p))
    {
        let left = info
            .not_after
            .duration_since(std::time::SystemTime::now())
            .unwrap_or_default();
        let life = info.lifetime().max(std::time::Duration::from_secs(1));
        let level = if left.is_zero() {
            Level::Fail
        } else if left.as_secs_f64() < life.as_secs_f64() / 4.0 {
            Level::Warn
        } else {
            Level::Ok
        };
        c.add(
            level,
            "certificate",
            format!("{} left of {}", span(left), span(life)),
            Some("the front renews it while it runs: check its log (<dir>/logs/front.log) for ACME errors".into()),
        );
    }
}

/// Tailscale ready for the mode front.json names, the mapping live and this front's, and the front listening where
/// tailscaled proxies.
fn check_tailscale(c: &mut Checks, s: &Seen, t: &front::tailscale::Config) {
    use front::tailscale::Mapping;
    let again = format!("ampup-memory front --tailscale {}", t.mode.name());
    let seen = front::tailscale::look(t);
    if let Err(p) = &seen.ready {
        c.add(Level::Fail, "tailscale", p.why.clone(), Some(p.fix.clone()));
        return;
    }
    let url = format!("https://{}", seen.name.clone().unwrap_or_default());
    c.add(
        Level::Ok,
        "tailscale",
        format!(
            "{} ({}), {url}",
            t.mode.name(),
            if t.public() {
                "public through Funnel"
            } else {
                "tailnet only"
            }
        ),
        None,
    );
    match &seen.mapping {
        Some(Mapping::Ours { funnel }) if *funnel == t.public() => c.add(
            Level::Ok,
            "tailscale mapping",
            format!("{url} -> {}", t.target()),
            None,
        ),
        Some(Mapping::Ours { .. }) => c.add(
            Level::Fail,
            "tailscale mapping",
            format!(
                "{url} proxies here but is {}",
                if t.public() { "tailnet only" } else { "public" }
            ),
            Some(again.clone()),
        ),
        Some(Mapping::Missing) => c.add(
            Level::Fail,
            "tailscale mapping",
            format!("Tailscale serves nothing on {url}"),
            Some(again.clone()),
        ),
        Some(Mapping::Theirs(w)) => c.add(
            Level::Fail,
            "tailscale mapping",
            format!("{w}: this program leaves it alone"),
            Some(format!(
                "move that off port 443 (`tailscale funnel status`), then {again}"
            )),
        ),
        None => c.add(
            Level::Warn,
            "tailscale mapping",
            "`tailscale funnel status` didn't answer".into(),
            Some("check Tailscale".into()),
        ),
    }
    if let Some(pid) = front::running(&s.dir) {
        match crate::engine::listener(t.port()) {
            Some(l) if l == pid => c.add(
                Level::Ok,
                "tailscale listener",
                format!("the front listens on 127.0.0.1:{}", t.port()),
                None,
            ),
            other => c.add(
                Level::Fail,
                "tailscale listener",
                match other {
                    Some(l) => format!(
                        "127.0.0.1:{} is held by another program ({})",
                        t.port(),
                        crate::engine::who(Some(l))
                    ),
                    None => format!(
                        "the running front doesn't listen on 127.0.0.1:{} (started before Tailscale was set up?)",
                        t.port()
                    ),
                },
                Some(format!(
                    "restart the front: launchctl kickstart -k gui/$(id -u)/{}",
                    front::LAUNCHD_LABEL
                )),
            ),
        }
    }
}

/// front.json's browser origins are all origins, and the running engine lets in exactly those.
fn check_origins(c: &mut Checks, s: &Seen) {
    let (ok, bad) = match origins::saved(&s.dir) {
        Ok(v) => v,
        Err(e) => {
            return c.add(
                Level::Fail,
                "browser origins",
                format!("{e:#}"),
                Some("fix or remove front.json, then `ampup-memory personal init`".into()),
            );
        }
    };
    if !bad.is_empty() {
        c.add(
            Level::Warn,
            "browser origins",
            format!(
                "front.json allowed_origins holds {}, which this server doesn't let in (not an origin, or a loopback one): left out",
                bad.join(", ")
            ),
            Some(format!(
                "ampup-memory personal origins remove '{}' (then add the extension's real origin)",
                bad[0]
            )),
        );
    }
    let serving = match &s.state {
        Some(State::Serving { pid, .. }) => Some(*pid),
        _ => None,
    };
    match serving.map(|pid| (pid, origins::stale(&s.dir, pid))) {
        Some((pid, Some(true))) => c.add(
            Level::Warn,
            "browser origins",
            format!(
                "the running engine (pid {pid}) lets in {}, front.json says {}",
                match origins::running(pid).unwrap_or_default() {
                    v if v.is_empty() => "none".to_string(),
                    v => v.join(", "),
                },
                if ok.is_empty() {
                    "none".to_string()
                } else {
                    ok.join(", ")
                }
            ),
            Some("ampup-memory personal init (restarts the engine with front.json's)".into()),
        ),
        _ if ok.is_empty() => c.add(
            Level::Ok,
            "browser origins",
            "none: no browser extension reaches the engine".into(),
            None,
        ),
        Some((_, None)) => c.add(
            Level::Warn,
            "browser origins",
            format!(
                "{}; couldn't read what the running engine lets in",
                ok.join(", ")
            ),
            None,
        ),
        _ => c.add(
            Level::Ok,
            "browser origins",
            format!(
                "{} (with a key, on the keyed port only){}",
                ok.join(", "),
                if serving.is_some() {
                    ""
                } else {
                    "; the engine starts with them"
                }
            ),
            None,
        ),
    }
}

/// The running engine's environment holds nothing that sends data anywhere but the chosen model provider.
fn check_env(c: &mut Checks, pid: u32) {
    let Some(names) = engine::env_names_of(pid) else {
        c.add(
            Level::Warn,
            "engine environment",
            format!("couldn't read pid {pid}'s environment"),
            None,
        );
        return;
    };
    let risky: Vec<&String> = names.iter().filter(|n| phones_home(n)).collect();
    let extra: Vec<&String> = names
        .iter()
        .filter(|n| !expected_var(n) && !phones_home(n))
        .collect();
    let telemetry_on = !names.iter().any(|n| *n == settings::TELEMETRY.name);
    let embed_unpinned = !names.iter().any(|n| *n == settings::EMBED.name);
    let restart = "it was started some other way (a session's autostart, or by hand): stop it (`kill <pid>`) \
                   and run `ampup-memory personal init`, which starts it with a clean environment"
        .to_string();
    if !risky.is_empty() || telemetry_on || embed_unpinned {
        let mut why = Vec::new();
        if !risky.is_empty() {
            why.push(format!(
                "holds {}",
                risky
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if telemetry_on {
            why.push("AMPUP_MEMORY_TELEMETRY=off isn't set".into());
        }
        if embed_unpinned {
            why.push("AMPUP_MEMORY_EMBED=local isn't set".into());
        }
        c.add(
            Level::Fail,
            "engine environment",
            why.join("; "),
            Some(restart),
        );
    } else if !extra.is_empty() {
        c.add(
            Level::Warn,
            "engine environment",
            format!(
                "no keys, but more than this program passes: {}",
                extra
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some(restart),
        );
    } else {
        c.add(
            Level::Ok,
            "engine environment",
            "clean (HOME, PATH, locale, embeddings local, telemetry off; the model key lives in llm.json)".into(),
            None,
        );
    }
}

/// macOS: the machine must stay awake for other devices to reach it (`pmset -g`, read only).
fn check_sleep(c: &mut Checks) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let Ok(out) = Command::new("/usr/bin/pmset")
        .arg("-g")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(line) = text
        .lines()
        .map(str::trim)
        .find(|l| l.split_whitespace().next() == Some("sleep"))
    else {
        return;
    };
    let minutes: Option<u64> = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
    let fix =
        "keep it awake on power: `sudo pmset -c sleep 0` (or System Settings > Battery > Options: \
               Prevent automatic sleeping on power adapter when the display is off)"
            .to_string();
    match minutes {
        Some(0) => c.add(
            Level::Ok,
            "sleep",
            "this Mac doesn't sleep by itself".into(),
            None,
        ),
        Some(m) => c.add(
            Level::Warn,
            "sleep",
            format!(
                "this Mac sleeps after {m} min idle{}: other devices lose the memory then",
                {
                    if line.contains("prevented") {
                        " (prevented for now by a running app)"
                    } else {
                        ""
                    }
                }
            ),
            Some(fix),
        ),
        None => {}
    }
}

fn check_disk(c: &mut Checks, dir: &Path) {
    let at = if dir.exists() {
        dir.to_path_buf()
    } else {
        dir.parent().map(Path::to_path_buf).unwrap_or_default()
    };
    let Ok(out) = Command::new("df")
        .arg("-k")
        .arg(&at)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    // `Filesystem 1024-blocks Used Available ...`: the fourth column of the last line.
    let Some(avail_kb) = text
        .lines()
        .last()
        .and_then(|l| l.split_whitespace().nth(3))
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    let avail = avail_kb * 1024;
    let gb = 1u64 << 30;
    let level = if avail < gb {
        Level::Fail
    } else if avail < 5 * gb {
        Level::Warn
    } else {
        Level::Ok
    };
    c.add(
        level,
        "disk",
        format!("{} free where the data is", files::human_bytes(avail)),
        Some("free some space: the engine stops committing when the disk is full".into()),
    );
}
