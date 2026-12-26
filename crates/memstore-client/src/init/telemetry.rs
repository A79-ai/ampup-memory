//! `ampup-memory-client telemetry [on|off]`: Claude Code's OpenTelemetry export alone, for a machine that has the
//! plugin already. `/ampup-memory:login` runs it after a sign-in: bare, to learn whether to ask the person and what
//! would change; then `on` or `off` as they answer. The settings and the key are `init`'s own ([`super`]), so
//! `init --remove` takes out what this put in, and the other way round.
//!
//! An administrator turns it on for everyone instead with what `managed-settings` prints ([`managed_settings`]): its
//! helper ([`managed_headers`]) makes each person's key once they have signed in.

use super::*;
use crate::settings::{self, TELEMETRY_MANAGED};

/// Kept beside the sign-in once a person turns the export down, so the next sign-in doesn't ask again.
const DECLINED_FILE: &str = "telemetry-declined";

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Switch {
    On,
    Off,
}

/// Where the memory's hooks here send, and who is signed in there: where the export goes too.
struct Place {
    server: String,
    org: String,
}

/// `numbers`: with `on`, only the numbers go ([`CARRIES_NUMBERS`]), never the words.
pub async fn run(switch: Option<Switch>, numbers: bool) -> Result<()> {
    let home = crate::naming::home_dir().context("HOME is not set")?;
    let settings = claude_settings(&home, false);
    match switch {
        None => say(&settings),
        Some(Switch::On) => on(&settings, numbers).await,
        Some(Switch::Off) => off(&settings).await,
    }
}

/// The memory in use here, where a person is signed in to it. Err: why there is none, in a few words.
fn place() -> Result<Place, String> {
    let (server, org) = crate::hook::Client::from_env(Duration::from_secs(30)).place();
    let org = org.ok_or("no org is in use here")?;
    match client::Credentials::load_for(&server, Some(&org)) {
        Ok(Some(c)) if c.api_key.is_none() => Ok(Place { server, org }),
        Ok(Some(_)) => Err("an API key is signed in here, not a person".into()),
        _ => Err(format!("nobody is signed in to {org} on {server}")),
    }
}

/// Where an export `init` or this turned on goes ([`export_target`]).
fn goes_to(settings: &Path) -> Option<(String, String)> {
    export_target(&settings_doc(settings).ok()?)
}

/// One line on how it stands, starting `Telemetry: on`, `off`, `elsewhere` or `not offered`; for `off` and
/// `elsewhere`, the ones to ask the person about, what it carries and the change to the settings follow.
fn say(settings: &Path) -> Result<()> {
    if managed() {
        println!(
            "Telemetry: on for everyone, set by your organization's administrator.\n{}",
            carries(managed_numbers())
        );
        return Ok(());
    }
    let p = match place() {
        Ok(p) => p,
        Err(why) => {
            println!("Telemetry: not offered: {why}.");
            return Ok(());
        }
    };
    let now = goes_to(settings);
    let here = now.as_ref() == Some(&(p.server.clone(), p.org.clone()));
    if here
        && blocked(settings, &p.server)?.is_none()
        && (kept_key(&p.server, &p.org) || old_key(settings).is_some())
    {
        let on = words_on(settings).join(", ");
        let what = match (numbers_only(settings), on.is_empty()) {
            (true, true) => {
                " Numbers only: `telemetry on` sends the prompts, answers and tools' contents too."
                    .to_string()
            }
            (true, false) => format!(" Set to numbers only, but your own {on} sends more."),
            (false, _) => " `telemetry on --numbers-only` sends the numbers alone.".to_string(),
        };
        println!("Telemetry: on, to {} on {}.{what}", p.org, p.server);
        return Ok(());
    }
    if let Some(why) = blocked(settings, &p.server)? {
        println!("Telemetry: not offered:\n{why}");
        return Ok(());
    }
    match &now {
        Some((server, org)) if (server, org) != (&p.server, &p.org) => println!(
            "Telemetry: elsewhere: it goes to {org} on {server}{}, and you are signed in to {} on {}{}.",
            key_of(server, org)
                .and_then(|k| k.user)
                .map_or(String::new(), |u| format!(" as {u}")),
            p.org,
            p.server,
            signed_in_as(&p.server, &p.org).map_or(String::new(), |u| format!(" as {u}"))
        ),
        _ if client::config_dir().join(DECLINED_FILE).exists() => {
            println!(
                "Telemetry: not offered: turned down here before (`telemetry on` turns it on)."
            );
            return Ok(());
        }
        _ => println!("Telemetry: off. It would go to {} on {}.", p.org, p.server),
    }
    println!("{CARRIES}");
    println!("With `telemetry on --numbers-only`: {CARRIES_NUMBERS}");
    // Named, never shown as a diff: an agent reads this, and the lines around a change may hold the person's secrets.
    let names: Vec<&str> = otel_env(&p.server, false)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    println!(
        "It changes {}: in `env`, {} (any you set yourself stay as they are) and {MARK}, which marks them; and {HELPER}, \
         which runs this client for a key of your own that only sends your traces.",
        settings.display(),
        names.join(", ")
    );
    Ok(())
}

/// An ingest key an older `init` wrote into the settings, with the server and org it is of.
fn older_key(settings: &Path) -> Option<(String, String, String)> {
    let name = old_key(settings)?;
    let (server, org) = goes_to(settings)?;
    Some((server, org, name))
}

/// Turns the export on, or moves it to the memory in use now. The key is made first: where the server refuses one (a
/// viewer, a server from before personal ingest keys) the settings stay as they were.
async fn on(settings: &Path, numbers: bool) -> Result<()> {
    let p = place().map_err(|why| anyhow::anyhow!("telemetry stays off: {why}"))?;
    if let Some(why) = blocked(settings, &p.server)? {
        bail!("telemetry stays as it is:\n{why}");
    }
    let was = goes_to(settings).filter(|w| *w != (p.server.clone(), p.org.clone()));
    let old = older_key(settings);
    // As a dry run first: refused, it leaves no key behind.
    otel_edit(settings, &p.server, &p.org, numbers, true)?;
    own_key(&p.server, &p.org, true)
        .await
        .context("telemetry stays as it is")?;
    if let Some(note) = otel_edit(settings, &p.server, &p.org, numbers, false)? {
        println!("note: {note}");
    }
    let _ = std::fs::remove_file(client::config_dir().join(DECLINED_FILE));
    println!(
        "Telemetry: on{}, to {} on {}, from your next session ({}).",
        if numbers { ", numbers only" } else { "" },
        p.org,
        p.server,
        settings.display()
    );
    if let Some((server, org, name)) = &old {
        revoke(server, org, name).await;
    }
    if let Some((server, org)) = was
        && let Some(k) = take_key(&server, &org)?
    {
        revoke(&server, &org, &k.name).await;
    }
    Ok(())
}

/// Turns the export off where `init` or this turned it on, revokes its key, and remembers the answer.
async fn off(settings: &Path) -> Result<()> {
    if managed() {
        bail!(
            "your organization's administrator sends telemetry for everyone: only they turn it off"
        );
    }
    client::write_private(DECLINED_FILE, "")?;
    let (was, old) = (goes_to(settings), older_key(settings));
    otel_remove(settings, None, false)?;
    println!("Telemetry: off. `ampup-memory-client telemetry on` turns it on.");
    if let Some((server, org, name)) = &old {
        revoke(server, org, name).await;
    }
    if let Some((server, org)) = was
        && let Some(k) = take_key(&server, &org)?
    {
        revoke(&server, &org, &k.name).await;
    }
    Ok(())
}

/// Whether an administrator's managed settings send the export for everyone: as Claude Code hands its commands their
/// `env`, or, in a terminal, as the settings file on this machine or the ones claude.ai last delivered say.
pub(super) fn managed() -> bool {
    let set = |v: &Value| v["env"][TELEMETRY_MANAGED.name()].as_str() == Some("1");
    let delivered = crate::naming::home_dir()
        .map(|h| claude_settings(&h, false).with_file_name("remote-settings.json"));
    TELEMETRY_MANAGED.get()
        || std::iter::once(super::managed_settings())
            .chain(delivered)
            .any(|p| hook_install::read_json(&p).is_ok_and(|v| set(&v)))
}

/// Whether those managed settings send the numbers alone, as Claude Code hands its commands their `env`.
fn managed_numbers() -> bool {
    (NUMBERS.iter()).all(|(k, _, none)| std::env::var(k).is_ok_and(|v| v == *none))
}

/// `managed-settings`: Claude Code's managed settings that give everyone the plugin and the memory in use here and,
/// with `export`, send each person's OpenTelemetry to it as theirs, the `numbers` alone where that is asked. Printed to be pasted, never written.
pub fn managed_settings(export: bool, numbers: bool) -> Result<()> {
    let p = place().map_err(|why| anyhow::anyhow!("sign in to the org first: {why}"))?;
    // Both go into a command every machine in the company runs.
    let plain = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._:/[]".contains(c))
    };
    if !plain(&p.server) || !plain(&p.org) {
        bail!("{} on {} can't be named in a command", p.org, p.server);
    }
    let mut doc = json!({
        "extraKnownMarketplaces": {"ampup-memory": {
            "source": {"source": "github", "repo": "A79-ai/ampup-memory"}, "autoUpdate": true,
        }},
        "enabledPlugins": {"ampup-memory@ampup-memory": true},
        "env": {settings::URL.name(): p.server, settings::ORG.name(): p.org},
    });
    if export {
        let env = doc["env"].as_object_mut().expect("an object above");
        for (name, value) in otel_env(&p.server, numbers) {
            env.insert(name.into(), json!(value));
        }
        // Each signal's own endpoint, and the headers, so that one a person has set for another backend neither takes
        // this export elsewhere nor sends that backend's secret here.
        for (name, path) in SIGNAL_ENDPOINTS.into_iter().zip(["/v1/traces", "/v1/logs"]) {
            env.insert(name.into(), json!(format!("{}{path}", p.server)));
        }
        for name in std::iter::once(HEADERS).chain(SIGNAL_HEADERS) {
            env.insert(name.into(), json!(format!("x-memstore-org={}", p.org)));
        }
        env.insert(TELEMETRY_MANAGED.name().into(), json!("1"));
        doc[HELPER] = json!(managed_helper(&p.server, &p.org));
    }
    println!("{doc:#}");
    eprintln!(
        "\nPaste it into Claude Code's managed settings (claude.ai: Organization settings > Claude Code > Managed \
         settings; an Owner can), merged with what is there. Each person then restarts Claude Code once, which loads the plugin, and runs \
         /ampup-memory:login once.{}",
        match export {
            true => format!(
                "\nNobody is asked about telemetry then, so tell people what is sent. {}",
                carries(numbers)
            ),
            false => String::new(),
        }
    );
    Ok(())
}

/// The helper for every machine: the client where the plugin installs it, as a POSIX shell finds it, else as
/// Windows' cmd does; before it is installed, no headers rather than an error in each session. cmd expands no `${HOME:?}`,
/// and `?` is in no Windows file's name: a plain `$HOME` there would be a folder of that name in the repository the
/// session runs in, and what it holds would run.
fn managed_helper(server: &str, org: &str) -> String {
    let args = format!("otel-headers {server} --org {org} --managed");
    format!(
        "\"${{HOME:?}}/.local/bin/ampup-memory-client\" {args} || \"%USERPROFILE%\\.local\\bin\\ampup-memory-client.exe\" \
         {args} || echo {{}}"
    )
}

/// `otel-headers --managed`: the headers with the signed-in person's own key, made the first time (their
/// administrator turned the export on, so they aren't asked). Signed out, or where the server makes them no key, no
/// headers: the server refuses the export, and it starts on its own once they sign in.
pub async fn managed_headers(server: &str, org: &str) -> Result<()> {
    let person = client::Credentials::load_for(server, Some(org))
        .ok()
        .flatten()
        .is_some_and(|c| c.api_key.is_none());
    let key = match person {
        true => own_key(server, org, false).await,
        false => Err(anyhow::anyhow!("nobody is signed in to {org} on {server}")),
    };
    match key {
        Ok(k) => println!(
            "{}",
            json!({"Authorization": format!("Bearer {}", k.key), "x-memstore-org": org})
        ),
        Err(e) => {
            eprintln!("no telemetry: {e:#}");
            println!("{{}}");
        }
    }
    Ok(())
}
