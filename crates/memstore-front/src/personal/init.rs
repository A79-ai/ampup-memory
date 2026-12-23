//! `init`: sets personal mode up in a data directory and brings the engine up on it. Run again, it reports what
//! is already set and changes nothing (unless asked for another port or model).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde_json::json;

use crate::engine::{self, Engine, State};
use crate::{files, front, origins};

/// The model the engine learns with. Only the chosen provider's key is read from this shell, and only to save
/// it in `llm.json` (readable by you alone).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Provider {
    /// No model: memory is kept and searched; nothing is extracted or learned. Nothing leaves the machine.
    Off,
    /// A local Ollama (http://localhost:11434 unless --model-url names another). Nothing leaves the machine.
    Ollama,
    /// Gemini, with GEMINI_API_KEY (or GOOGLE_API_KEY) from this shell.
    Gemini,
    /// The Claude Code you are signed in to (`claude` on the PATH); your plan's usage applies. No key.
    Claude,
    /// The Codex you are signed in to (`codex` on the PATH); your plan's usage applies. No key.
    Codex,
    /// OpenRouter, with OPENROUTER_API_KEY from this shell.
    Openrouter,
    /// OpenAI (or any OpenAI-compatible server with --model-url, and its key as AMPUP_MEMORY_LLM_KEY), with
    /// OPENAI_API_KEY from this shell.
    Openai,
    /// Anthropic, with ANTHROPIC_API_KEY from this shell.
    Anthropic,
}

impl Provider {
    /// The engine's name for it (`AMPUP_MEMORY_LLM`).
    fn name(self) -> &'static str {
        match self {
            Provider::Off => "off",
            Provider::Ollama => "ollama",
            Provider::Gemini => "gemini",
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Openrouter => "openrouter",
            Provider::Openai => "openai",
            Provider::Anthropic => "anthropic",
        }
    }

    /// The vendor's own key variables, the first preferred.
    fn key_vars(self) -> &'static [&'static str] {
        match self {
            Provider::Gemini => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            Provider::Openrouter => &["OPENROUTER_API_KEY"],
            Provider::Anthropic => &["ANTHROPIC_API_KEY"],
            Provider::Openai => &["OPENAI_API_KEY"],
            Provider::Off | Provider::Ollama | Provider::Claude | Provider::Codex => &[],
        }
    }

    /// The coding agent's CLI it runs for each model call, signed in as you are.
    fn cli(self) -> Option<&'static str> {
        match self {
            Provider::Claude => Some("claude"),
            Provider::Codex => Some("codex"),
            _ => None,
        }
    }

    /// What `provider` `llm.json` holds once the engine saved it: `claude` and `codex` are its `command` provider,
    /// with the CLI's path.
    fn saved_as(self) -> &'static str {
        match self.cli() {
            Some(_) => "command",
            None => self.name(),
        }
    }
}

pub struct Args {
    pub dir: Option<PathBuf>,
    pub port: Option<u16>,
    pub keyed_port: Option<u16>,
    pub model: Option<Provider>,
    pub model_name: Option<String>,
    pub model_url: Option<String>,
}

pub fn run(a: Args) -> Result<()> {
    if a.port == Some(0) || a.keyed_port == Some(0) {
        bail!("port 0 isn't a port");
    }
    if a.model.is_none() && (a.model_name.is_some() || a.model_url.is_some()) {
        bail!("--model-name and --model-url go with --model");
    }
    if let Some(p) = a.model
        && a.model_url.is_some()
        && matches!(
            p,
            Provider::Off | Provider::Gemini | Provider::Claude | Provider::Codex
        )
    {
        bail!(
            "--model-url goes with ollama, openai (any OpenAI-compatible server), openrouter or anthropic, not {}",
            p.name()
        );
    }
    let dir = files::resolve_dir(a.dir.as_deref())?;
    // A port someone else holds is refused before anything is written.
    let port0 = a
        .port
        .or(files::read_personal(&dir)
            .as_ref()
            .and_then(files::personal_port))
        .unwrap_or(files::DEFAULT_PORT);
    if let st @ (State::OtherEngineOnPort { .. } | State::OtherProgramOnPort { .. }) =
        engine::state(&dir, port0)
    {
        bail!(
            "the engine can't start on {}: {}. Free the port, or choose another with `ampup-memory personal init \
             --port <port>`; nothing was changed",
            dir.display(),
            engine::describe(&st, port0)
        );
    }
    // The engine is this binary, run as a process of its own.
    let eng = engine::this()?;
    let made = files::create_private_dir(&dir)?;
    let dir = files::canonical(&dir)?;
    println!("AmpUp Memory personal server: {}", dir.display());
    if made {
        println!(
            "  data            created {} (readable by you alone)",
            dir.display()
        );
    }
    println!("  engine binary   {} {}", eng.bin.display(), eng.version);

    // No session's autostart starts an engine on this directory while this runs.
    let _start_lock = engine::take_start_lock(&dir, engine::START_WAIT)?;
    let mut changed = made;

    // personal.json
    let existing = files::read_personal(&dir);
    let old_port = existing.as_ref().and_then(files::personal_port);
    let port = a.port.or(old_port).unwrap_or(files::DEFAULT_PORT);
    let port_changed = existing.is_some() && old_port.unwrap_or(files::DEFAULT_PORT) != port;
    if port_changed {
        // The new port must be free before anything is stopped or rewritten.
        match engine::probe(port) {
            engine::Answer::Free => {}
            _ => bail!(
                "port {port} is in use ({}): choose another with --port; nothing was changed",
                engine::who(engine::listener(port))
            ),
        }
    }

    // The keyed port: where the front forwards, keys only. Another program's is refused before anything changes.
    let front_cfg = front::load(&dir)?;
    let keyed = a
        .keyed_port
        .or(front_cfg.keyed_port)
        .unwrap_or_else(|| port.wrapping_add(1).max(1));
    if keyed == port {
        bail!(
            "the keyed port can't be the engine's port ({port}): choose another with --keyed-port; nothing was changed"
        );
    }
    // A running front keeps forwarding to the keyed port it started with: moving the engine's ports under it could
    // point it at another program, or at the engine's local port (this machine's admin).
    if let Some(pid) = front::running(&dir)
        && (port_changed || front_cfg.keyed_port.is_some_and(|k| k != keyed))
    {
        bail!(
            "the front (pid {pid}) forwards to the engine's keyed port {}: stop it before changing the engine's \
             ports, then start it again; nothing was changed",
            front_cfg.keyed_port.unwrap_or(keyed)
        );
    }
    let owner = engine::lock_holder(&dir);
    if let Some(l) = engine::listener(keyed).filter(|l| Some(*l) != owner) {
        bail!(
            "port {keyed} (the engine's keyed port) is in use ({}): choose another with --keyed-port; nothing was \
             changed",
            engine::who(Some(l))
        );
    }
    let running_keyed = owner
        .and_then(engine::command_of)
        .and_then(|c| engine::keyed_port_of(&c));
    let keyed_changed = owner.is_some() && running_keyed != Some(keyed);

    // A model or port change restarts the engine: refuse up front, before anything is saved, where it can't be
    // stopped from here (the engine's own service, an engine command at work).
    if (a.model.is_some() || port_changed || keyed_changed) && engine::lock_holder(&dir).is_some() {
        engine::stoppable(&dir)?;
    }

    // llm.json: saved when a model is asked for, or where none is saved yet (then `off`).
    let before = std::fs::read(dir.join(files::LLM_FILE)).ok();
    let model_said = match (a.model, &before) {
        (Some(p), _) => Some(save_model(&eng, &dir, p, &a)?),
        (None, None) => Some(save_model(&eng, &dir, Provider::Off, &a)?),
        (None, Some(_)) => None,
    };
    let model_changed = std::fs::read(dir.join(files::LLM_FILE)).ok() != before;
    let model_words = files::model_words(&dir).unwrap_or_else(|| "none saved".into());
    match (&model_said, model_changed) {
        (Some(_), true) => {
            changed = true;
            println!("  model           saved: {model_words}");
        }
        _ => println!("  model           already set: {model_words}"),
    }

    // The engine. One that lets in other browser origins than front.json names restarts (it reads them only when it
    // starts); where its environment can't be read, it is left as it is.
    let state = engine::state(&dir, port);
    let origins_changed = match state {
        State::Serving { pid, .. } => origins::stale(&dir, pid) == Some(true),
        _ => false,
    };
    println!(
        "  browser origins {}",
        origins::saved(&dir)
            .map(|(ok, _)| if ok.is_empty() {
                "none (`ampup-memory personal origins add <origin>` lets a browser extension in)"
                    .to_string()
            } else {
                ok.join(", ")
            })
            .unwrap_or_else(|e| format!("{e:#}"))
    );
    let restart = model_changed || port_changed || keyed_changed || origins_changed;
    let pid = match state {
        State::Serving { pid, ready } if !restart => {
            println!(
                "  engine          already {}",
                engine::describe(&State::Serving { pid, ready }, port)
            );
            write_flag(&dir, existing.as_ref(), port, keyed, &mut changed)?;
            pid
        }
        State::Stopped => {
            write_flag(&dir, existing.as_ref(), port, keyed, &mut changed)?;
            changed = true;
            start(&dir, port, keyed)?
        }
        State::OtherEngineOnPort { .. } | State::OtherProgramOnPort { .. } => bail!(
            "the engine can't start on {}: {}. Free the port, or choose another with `ampup-memory personal init \
             --port <port>`",
            dir.display(),
            engine::describe(&state, port)
        ),
        State::Serving { .. } | State::HeldNotServing { .. } => {
            let Some(s) = engine::stoppable(&dir)? else {
                bail!("{} changed while this ran: run it again", dir.display());
            };
            println!(
                "  engine          restarting pid {} ({})",
                s.pid,
                if model_changed {
                    "the model changed"
                } else if port_changed {
                    "the port changed"
                } else if keyed_changed {
                    "it isn't serving the keyed port the front forwards to"
                } else if origins_changed {
                    "the browser origins changed"
                } else {
                    "it doesn't answer on the port it should"
                }
            );
            let held = engine::stop(&dir, &s, engine::STOP_WITHIN)?;
            drop(held);
            write_flag(&dir, existing.as_ref(), port, keyed, &mut changed)?;
            changed = true;
            start(&dir, port, keyed)?
        }
    };
    if personal_schema(&eng, port) {
        changed = true;
    }
    if !changed {
        println!("Nothing to change: everything was already set.");
    }
    let _ = pid;
    whats_next(&dir, port);
    Ok(())
}

/// Writes `personal.json` where it is missing or names another port (keeping `created` and anything else in
/// it), and says what it holds.
fn write_flag(
    dir: &Path,
    existing: Option<&serde_json::Map<String, serde_json::Value>>,
    port: u16,
    keyed: u16,
    changed: &mut bool,
) -> Result<()> {
    let mut fc = front::load(dir)?;
    if fc.keyed_port != Some(keyed) {
        fc.keyed_port = Some(keyed);
        front::save(dir, &fc)?;
        *changed = true;
        println!(
            "  keyed port      {keyed}: saved in {} (the front forwards there; it takes keys only)",
            front::config_path(dir).display()
        );
    } else {
        println!(
            "  keyed port      already {keyed} ({})",
            front::config_path(dir).display()
        );
    }
    let f = dir.join(files::PERSONAL_FILE);
    match existing {
        None => {
            files::write_personal(dir, &files::new_personal(port))?;
            *changed = true;
            println!("  personal mode   on: wrote {} (port {port})", f.display());
        }
        Some(p) if files::personal_port(p) != Some(port) => {
            let mut p = p.clone();
            p.insert("port".into(), port.into());
            p.entry("version").or_insert(1.into());
            p.entry("created").or_insert(files::now_rfc3339().into());
            files::write_personal(dir, &p)?;
            *changed = true;
            println!(
                "  personal mode   on: port set to {port} in {}",
                f.display()
            );
        }
        Some(p) => println!(
            "  personal mode   already on ({}, port {port}{})",
            f.display(),
            p.get("created")
                .and_then(|c| c.as_str())
                .map(|c| format!(", since {c}"))
                .unwrap_or_default()
        ),
    }
    Ok(())
}

/// Types the memory with the engine's `personal` schema, where the engine has one and the memory has no schema
/// yet: what the person's chats and notes say of them is then learned as who they are (their work, home, health,
/// routines, preferences, the people they know), and a restated routine or plan replaces the older one. An engine
/// from before it, or a memory typed already, is left as it is. Says what it did; true if it set it. Never fails
/// `init`: memory works without it.
fn personal_schema(eng: &Engine, port: u16) -> bool {
    // An engine from before the personal schema says so offline: `schema check` knows only its built-ins.
    let has = engine::clean_env(&mut Command::new(&eng.bin))
        .args(["schema", "check", "personal"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has {
        println!(
            "  schema          none: this engine has no personal schema (a newer engine learns your chats and \
             notes as who you are)"
        );
        return false;
    }
    // No org named: the engine's local caller acts on the one memory it serves.
    let set = json!({"op": "set_schema", "schema": "personal", "if_unset": true});
    match crate::oauth::keys::admin(port, &set) {
        Ok(v) => match v["kept"].as_str() {
            Some(kept) if kept.contains("schema personal ") => {
                println!("  schema          already personal");
                false
            }
            Some(kept) => {
                println!("  schema          kept: {kept} (set before; left as it is)");
                false
            }
            None => {
                println!(
                    "  schema          personal: your chats and notes are learned as who you are and what holds \
                     in your life"
                );
                true
            }
        },
        Err(e) => {
            println!("  schema          not set ({e:#}); run init again to retry");
            false
        }
    }
}

fn start(dir: &Path, port: u16, keyed: u16) -> Result<u32> {
    println!(
        "  engine          starting on http://127.0.0.1:{port}, keyed port {keyed} (a first start fetches the \
         embedding model)…"
    );
    let pid = engine::start(dir, port, keyed)?;
    println!(
        "  engine          {}",
        engine::describe(&engine::state(dir, port), port)
    );
    let _ = pid;
    Ok(pid)
}

/// `ampup-memory service save-model <dir>`, with the provider's variables and nothing else from this shell, then
/// checks that `llm.json` holds what was asked for.
fn save_model(eng: &Engine, dir: &Path, p: Provider, a: &Args) -> Result<String> {
    let mut cmd = Command::new(&eng.bin);
    engine::clean_env(&mut cmd);
    cmd.env("AMPUP_MEMORY_LLM", p.name());
    if p != Provider::Off {
        if let Some(m) = &a.model_name {
            cmd.env("AMPUP_MEMORY_LLM_MODEL", m);
        }
        if let Some(u) = &a.model_url {
            cmd.env("AMPUP_MEMORY_LLM_URL", u);
        }
    }
    // Claude Code or Codex: the engine keeps the path the CLI is found at on this PATH (a background engine's PATH
    // may not reach it), and runs it for each call, signed in as you are.
    if let Some(cli) = p.cli()
        && on_path(cli).is_none()
    {
        bail!(
            "--model {} runs `{cli}` for each model call, signed in as you are, but there is no `{cli}` on your \
             PATH: install it and sign in, or choose another model",
            p.name()
        );
    }
    // A server of one's own has a key of its own: the vendor's is saved only for the vendor's address.
    let own_key = (a.model_url.as_ref())
        .filter(|_| !p.key_vars().is_empty())
        .and_then(|_| memstore_client::settings::llm_key());
    if let Some(k) = own_key {
        cmd.env("AMPUP_MEMORY_LLM_KEY", k);
    } else if !p.key_vars().is_empty() {
        let found = p.key_vars().iter().find_map(|var| {
            std::env::var(var)
                .ok()
                .filter(|k| !k.trim().is_empty())
                .map(|k| (*var, k))
        });
        match found {
            Some((var, k)) => {
                cmd.env(var, k);
            }
            // An OpenAI-compatible server of one's own may take no key.
            None if p == Provider::Openai && a.model_url.is_some() => {}
            None => bail!(
                "--model {} needs {} in this shell: it is saved in {} (readable by you alone) and never goes on \
                 a command line",
                p.name(),
                p.key_vars().join(" (or ") + if p.key_vars().len() > 1 { ")" } else { "" },
                dir.join(files::LLM_FILE).display()
            ),
        }
    }
    let out = cmd
        .args(["service", "save-model"])
        .arg(dir)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("couldn't run {}", eng.bin.display()))?;
    if !out.status.success() {
        bail!(
            "saving the model failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    for note in (String::from_utf8_lossy(&out.stderr).lines()).filter(|l| l.starts_with("model: "))
    {
        println!("  {note}");
    }
    let saved = std::fs::read_to_string(dir.join(files::LLM_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    let provider = saved.as_ref().and_then(|v| v["provider"].as_str());
    let command = saved.as_ref().and_then(|v| v["command"].as_str());
    if provider != Some(p.saved_as()) || (p.cli().is_some() && command.is_none()) {
        bail!(
            "the engine ({} {}) didn't save {} as asked (llm.json names {}): it is older than this program needs; \
             update it (the AmpUp Memory installer)",
            eng.bin.display(),
            eng.version,
            p.name(),
            provider.unwrap_or("nothing")
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `name` on this shell's PATH, the one the engine is given.
fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|b| std::fs::metadata(b).is_ok_and(|m| m.is_file()))
}

fn whats_next(dir: &Path, port: u16) {
    println!("\nWhat's next:");
    println!(
        "  Claude Code:   /plugin marketplace add A79-ai/ampup-memory, then /plugin install ampup-memory@ampup-memory"
    );
    println!(
        "  Other agents:  ampup-memory hooks install --harness <agent>   (codex, gemini, cursor, copilot, opencode, …)"
    );
    let default = files::default_dir()
        .ok()
        .and_then(|d| files::canonical(&d).ok());
    if default.as_deref() == Some(dir) {
        println!("  They find this server through personal.json (port {port}): no sign-in.");
    } else {
        println!(
            "  Agents read personal.json in ~/.ampup-memory only: for this directory, set AMPUP_MEMORY_PERSONAL=1 \
             and AMPUP_MEMORY_LOCAL_PORT={port} in their environment."
        );
    }
    println!(
        "  Other devices: ampup-memory ca init, then ampup-memory front (HTTPS on the network;"
    );
    println!(
        "                 `ampup-memory front --tailscale funnel` for a public ts.net name that follows the Mac, or `ampup-memory front --acme \
         <domain or IP>` for a public certificate)"
    );
    println!(
        "  Check on it:   ampup-memory personal status (or doctor); back it up: ampup-memory personal backup"
    );
}
