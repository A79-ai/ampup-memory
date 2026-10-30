//! Keeping the client current with nothing for the person to run. A session's start checks, at most hourly and in
//! a detached copy of this process (it never holds the session up), whether a newer release is out and installs it
//! over this binary; the next hook runs the new one. A sign-in checks every time and waits for it, then runs the
//! new binary: a fix to signing in reaches the person at the moment they sign in. Whatever plugin version runs it,
//! a client keeps itself current from then on.
//!
//! The install is the public repository's `install.sh` at the release's tag (the plugin's own copy where a hook
//! names `CLAUDE_PLUGIN_ROOT`), which checks the archive's checksum and moves the binary into place whole. A build
//! that isn't a release (`cargo build`), a pinned `MEMSTORE_VERSION`, or `MEMSTORE_CLIENT_UPDATE=off` is left as it is.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

/// Set in the binary a sign-in runs after updating, so it doesn't update again.
const UPDATED: &str = "MEMSTORE_CLIENT_UPDATED";

fn repo() -> String {
    std::env::var("MEMSTORE_CLIENT_REPO").unwrap_or_else(|_| "A79-ai/ampup-memory".into())
}

/// A client release (`v0.1.7`) only: not a build that isn't one, nor the copy a server release bundles
/// (`v0.1.0-rc.22`), which the public client releases would replace with a different program's version.
fn enabled(current: &str) -> bool {
    current.starts_with('v')
        && !current.contains('-')
        && std::env::var_os("MEMSTORE_VERSION").is_none()
        && std::env::var("MEMSTORE_CLIENT_UPDATE").as_deref() != Ok("off")
        && std::env::var_os(UPDATED).is_none()
}

fn stamp() -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".cache")
        });
    cache.join("memstore").join("update-checked")
}

/// The newest release's tag: where GitHub's `releases/latest` redirects.
async fn latest() -> Option<String> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let r = http
        .get(format!("https://github.com/{}/releases/latest", repo()))
        .send()
        .await
        .ok()?;
    let to = r.headers().get("location")?.to_str().ok()?;
    let tag = to.rsplit_once("/releases/tag/")?.1;
    (!tag.is_empty()).then(|| tag.to_string())
}

/// Installs release `tag` into `dir`; whether it did.
fn install(tag: &str, dir: &Path) -> bool {
    let local = std::env::var_os("CLAUDE_PLUGIN_ROOT")
        .map(|r| PathBuf::from(r).join("bin").join("install.sh"))
        .filter(|p| p.is_file());
    let script = match &local {
        Some(p) => format!("sh '{}'", p.display()),
        None => format!(
            "curl -fsSL --retry 3 https://raw.githubusercontent.com/{}/{tag}/install.sh | sh",
            repo()
        ),
    };
    Command::new("sh")
        .args(["-c", &script])
        .env("MEMSTORE_VERSION", tag)
        .env("MEMSTORE_INSTALL_DIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Checks for a newer release than `current` and installs it over this binary; the binary installed, if it did.
pub async fn now(current: &str) -> Option<PathBuf> {
    if !enabled(current) {
        return None;
    }
    let stamp = stamp();
    if let Some(d) = stamp.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(&stamp, b"");
    let tag = latest().await?;
    if tag == current {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    install(&tag, dir).then(|| dir.join("memstore-client"))
}

/// At a session's start: at most hourly, a detached copy of this binary checks and installs (`update`), and the
/// hook goes on at once.
pub fn in_background(current: &str) {
    if !enabled(current) {
        return;
    }
    let fresh = std::fs::metadata(stamp())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < Duration::from_secs(3600));
    if fresh {
        return;
    }
    let _ = std::fs::write(stamp(), b"");
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe)
            .arg("update")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// Before a sign-in: updates, and where it did, runs the new binary with the same arguments in this one's place.
pub async fn before_sign_in(current: &str) {
    let Some(new) = now(current).await else {
        return;
    };
    use std::os::unix::process::CommandExt;
    let err = Command::new(new)
        .args(std::env::args_os().skip(1))
        .env(UPDATED, current)
        .exec();
    // Couldn't run it: carry on with this one.
    eprintln!("updated memstore-client, but couldn't run it: {err}");
}
