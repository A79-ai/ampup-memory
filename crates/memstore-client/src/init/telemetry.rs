//! `ampup-memory-client telemetry [on|off]`: Claude Code's OpenTelemetry export alone, for a machine that has the
//! plugin already. `/ampup-memory:login` runs it after a sign-in: bare, to learn whether to ask the person and what
//! would change; then `on` or `off` as they answer. The settings and the key are `init`'s own ([`super`]), so
//! `init --remove` takes out what this put in, and the other way round.

use super::*;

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

pub async fn run(switch: Option<Switch>) -> Result<()> {
    let home = crate::naming::home_dir().context("HOME is not set")?;
    let settings = claude_settings(&home, false);
    match switch {
        None => say(&settings),
        Some(Switch::On) => on(&settings).await,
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

/// Where an export `init` or this turned on goes: the server and org its helper names.
fn goes_to(settings: &Path) -> Option<(String, String)> {
    let doc = settings_doc(settings).ok()?;
    mark_of(&env_of(&doc))?;
    let (_, args) = doc[HELPER].as_str()?.split_once(" otel-headers ")?;
    let (server, org) = args.split_once(" --org ")?;
    Some((server.trim().to_string(), org.trim().to_string()))
}

/// One line on how it stands, starting `Telemetry: on`, `off`, `elsewhere` or `not offered`; for `off` and
/// `elsewhere`, the ones to ask the person about, what it carries and the change to the settings follow.
fn say(settings: &Path) -> Result<()> {
    let p = match place() {
        Ok(p) => p,
        Err(why) => {
            println!("Telemetry: not offered: {why}.");
            return Ok(());
        }
    };
    let now = goes_to(settings);
    if now.as_ref() == Some(&(p.server.clone(), p.org.clone())) && kept_key(&p.server, &p.org) {
        println!("Telemetry: on, to {} on {}.", p.org, p.server);
        return Ok(());
    }
    if let Some(why) = blocked(settings, &p.server)? {
        println!("Telemetry: not offered:\n{why}");
        return Ok(());
    }
    match &now {
        Some((server, org)) if (server, org) != (&p.server, &p.org) => println!(
            "Telemetry: elsewhere: it goes to {org} on {server}, and you are signed in to {} on {}.",
            p.org, p.server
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
    let (note, previews) =
        hook_install::previewing(|| otel_edit(settings, &p.server, &p.org, true))?;
    show(&previews, &note.into_iter().collect::<Vec<_>>());
    Ok(())
}

/// Turns the export on, or moves it to the memory in use now. The key is made first: where the server refuses one (a
/// viewer, a server from before personal ingest keys) the settings stay as they were.
async fn on(settings: &Path) -> Result<()> {
    let p = place().map_err(|why| anyhow::anyhow!("telemetry stays off: {why}"))?;
    if let Some(why) = blocked(settings, &p.server)? {
        bail!("telemetry stays as it is:\n{why}");
    }
    let was = goes_to(settings).filter(|w| *w != (p.server.clone(), p.org.clone()));
    let old = old_key(settings);
    own_key(&p.server, &p.org, true)
        .await
        .context("telemetry stays as it is")?;
    if let Some(note) = otel_edit(settings, &p.server, &p.org, false)? {
        println!("note: {note}");
    }
    let _ = std::fs::remove_file(client::config_dir().join(DECLINED_FILE));
    println!(
        "Telemetry: on, to {} on {}, from your next session ({}).",
        p.org,
        p.server,
        settings.display()
    );
    if let Some(name) = &old {
        revoke(&p.server, &p.org, name).await;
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
    client::write_private(DECLINED_FILE, "")?;
    let was = goes_to(settings);
    otel_remove(settings, was.as_ref().map(|(s, _)| s.as_str()), false)?;
    println!("Telemetry: off. `ampup-memory-client telemetry on` turns it on.");
    if let Some((server, org)) = was
        && let Some(k) = take_key(&server, &org)?
    {
        revoke(&server, &org, &k.name).await;
    }
    Ok(())
}
