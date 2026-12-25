//! Keeping the client current with nothing for the person to run. A session's start checks, at most hourly and in
//! a detached copy of this process (it never holds the session up), whether a newer release is out and installs it
//! over this binary; the next hook runs the new one. A sign-in checks every time and waits for it, then runs the
//! new binary: a fix to signing in reaches the person at the moment they sign in. Whatever plugin version runs it,
//! a client keeps itself current from then on.
//!
//! Client releases are the repository's `client-v*` tags (`client-v0.1.7`, built as `v0.1.7`); its `v*` tags are
//! server releases, which this never installs. The newest is the highest `client-v` version among its releases,
//! leaving out drafts and pre-releases.
//!
//! On Windows the client installs the release itself (`windows`, below). Elsewhere the install is the repository's
//! `install.sh` at the release's tag (the plugin's own copy where a hook names
//! `CLAUDE_PLUGIN_ROOT`), with `AMPUP_MEMORY_INSTALL=client`, which checks the archive's checksum and signature and moves
//! the binary into place whole. A build that isn't a release (`cargo build`), a pinned `AMPUP_MEMORY_VERSION`,
//! `AMPUP_MEMORY_CLIENT_UPDATE=off`, or personal mode ([`crate::local::personal`]: nothing on the machine calls out
//! unasked) is left as it is.
//!
//! The same hourly check keeps the Claude Code plugin current ([`crate::plugin_update`]).

use std::collections::BTreeMap;
#[cfg(not(windows))]
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

/// Set in the binary a sign-in runs after updating, so it doesn't update again.
const UPDATED: &str = "AMPUP_MEMORY_CLIENT_UPDATED";

/// The repository whose releases hold the client (`AMPUP_MEMORY_CLIENT_REPO`, for a fork).
fn repo() -> String {
    crate::settings::CLIENT_REPO
        .given()
        .unwrap_or_else(|| "A79-ai/ampup-memory".into())
}

/// The tag prefix of a client release.
const CLIENT_TAG: &str = "client-";

/// The public half of the key client releases are signed with (`CLIENT_SIGNING_KEY`, in the `release` environment:
/// .github/workflows/release.yml), as the uncompressed P-256 point `ring` takes: ECDSA P-256 with SHA-256 over the
/// archive, the ASN.1 signature beside it as `<archive>.sig`. The same key, as PEM, is in both install.sh files.
#[cfg_attr(not(windows), allow(dead_code))]
const RELEASE_KEY: [u8; 65] = [
    0x04, 0x24, 0x82, 0x1d, 0x8e, 0x80, 0xc1, 0x1d, 0x29, 0xa4, 0xb5, 0x79, 0x84, 0x3d, 0x65, 0x33,
    0x1c, 0x4c, 0x18, 0xb0, 0x16, 0x83, 0xff, 0x9b, 0xa7, 0x9a, 0x1f, 0xde, 0xf1, 0x2d, 0x99, 0xd3,
    0x3e, 0x25, 0x3a, 0x63, 0xa5, 0xd6, 0x51, 0x00, 0xad, 0x82, 0x2e, 0xe9, 0x1a, 0xe4, 0xad, 0x16,
    0x22, 0x18, 0x98, 0x12, 0xca, 0x29, 0x34, 0xab, 0x79, 0x98, 0x45, 0x3a, 0x04, 0x7b, 0xfd, 0xee,
    0x24,
];

/// The newest client release from before releases were signed: one after it is installed only with a signature that
/// verifies.
#[cfg_attr(not(windows), allow(dead_code))]
const LAST_UNSIGNED: (u64, u64, u64) = (0, 1, 60);

/// Whether client release `tag` may be installed given its archive and signature (`None` where the release has
/// none): a signature that is there must verify, and a release after [`LAST_UNSIGNED`] must have one.
#[cfg_attr(not(windows), allow(dead_code))]
fn signed_ok(tag: &str, archive: &[u8], sig: Option<&[u8]>) -> bool {
    match sig {
        Some(sig) => ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_ASN1,
            &RELEASE_KEY,
        )
        .verify(archive, sig)
        .is_ok(),
        None => tag
            .strip_prefix(CLIENT_TAG)
            .and_then(version)
            .is_some_and(|v| v <= LAST_UNSIGNED),
    }
}

/// `v1.2.3` (or `1.2.3`) as numbers; None for anything else, a pre-release (`v1.2.3-rc.1`) too.
pub(crate) fn version(v: &str) -> Option<(u64, u64, u64)> {
    let mut parts = v.strip_prefix('v').unwrap_or(v).split('.');
    let n = |p: Option<&str>| p?.parse::<u64>().ok();
    let got = (n(parts.next())?, n(parts.next())?, n(parts.next())?);
    parts.next().is_none().then_some(got)
}

/// The newest client release among a releases listing's (`GET /repos/{repo}/releases`): its tag and version.
fn newest_client(releases: &serde_json::Value) -> Option<(String, (u64, u64, u64))> {
    releases
        .as_array()?
        .iter()
        .filter(|r| r["draft"] != true && r["prerelease"] != true)
        .filter_map(|r| {
            let tag = r["tag_name"].as_str()?;
            Some((tag.to_string(), version(tag.strip_prefix(CLIENT_TAG)?)?))
        })
        .max_by_key(|(_, v)| *v)
}

/// A release (`v0.1.7`, or a server release's `v0.2.41`, whose client updates as the client release it was built
/// beside): not a build that isn't one (`v0.1.7-3-g1a2b3c4`, `0.1.0`).
pub(crate) fn enabled(current: &str) -> bool {
    current.starts_with('v')
        && !current.contains('-')
        && crate::settings::VERSION.given().is_none()
        && crate::settings::CLIENT_UPDATE.get()
        && std::env::var_os(UPDATED).is_none()
        && !crate::local::personal()
}

/// Where the client keeps what its updates need between runs.
pub(crate) fn cache_dir() -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".cache")
        });
    cache.join("memstore")
}

fn stamp() -> PathBuf {
    cache_dir().join("update-checked")
}

/// The newest client release after `mine` with a build for this machine: its tag (`client-v0.1.7`).
///
/// From the releases page's feed, as install.sh and the npm launcher read it: a page, with no hourly limit, where
/// GitHub's API allows an address 60 unauthenticated lookups an hour, which an office shares. The API is asked only
/// where the feed can't be read or names no client release.
async fn latest(mine: Option<(u64, u64, u64)>) -> Option<String> {
    // A network that drops traffic to GitHub (an engine in a closed network) would hold a sign-in the whole 10 s;
    // a reachable GitHub connects in well under 2 s, so a sign-in there waits at most that long.
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(10))
        .user_agent(crate::naming::CLIENT_BIN)
        // A release's file is a redirect to it, which is all `has_build` asks.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let Some(tags) = from_feed(&http).await else {
        let (tag, v) = from_api(&http).await?;
        return (Some(v) > mine).then_some(tag);
    };
    for (v, tag) in tags.into_iter().rev() {
        if Some(v) <= mine {
            return None;
        }
        // The feed names a tag before its release is built, and one whose build failed.
        if has_build(&http, &tag).await {
            return Some(tag);
        }
    }
    None
}

/// The client releases on the newest page of the feed that has any, lowest first; None where it can't be read or
/// names none. A page is ten releases, the server's among them.
async fn from_feed(http: &reqwest::Client) -> Option<BTreeMap<(u64, u64, u64), String>> {
    const PAGES: usize = 5;
    let base = format!("https://github.com/{}/releases.atom", repo());
    let mut url = base.clone();
    for _ in 0..PAGES {
        let page = http.get(&url).send().await.ok()?;
        let page = page.error_for_status().ok()?.text().await.ok()?;
        let tags: Vec<&str> = page
            .split("/releases/tag/")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        let clients: BTreeMap<_, _> = tags
            .iter()
            .filter_map(|t| Some((version(t.strip_prefix(CLIENT_TAG)?)?, t.to_string())))
            .collect();
        if !clients.is_empty() {
            return Some(clients);
        }
        url = format!("{base}?after={}", tags.last()?);
    }
    None
}

/// Whether release `tag` has this machine's build.
async fn has_build(http: &reqwest::Client, tag: &str) -> bool {
    let os = match std::env::consts::OS {
        "macos" => "apple-darwin",
        "windows" => "pc-windows-msvc",
        _ => "unknown-linux-gnu",
    };
    // Windows on Arm runs the x86_64 build.
    let arch = match std::env::consts::OS {
        "windows" => "x86_64",
        _ => std::env::consts::ARCH,
    };
    let url = format!(
        "https://github.com/{}/releases/download/{tag}/{}-{arch}-{os}.tar.gz",
        repo(),
        crate::naming::CLIENT_BIN
    );
    let answer = http.head(url).send().await;
    answer.is_ok_and(|r| r.status().is_success() || r.status().is_redirection())
}

/// The newest client release by GitHub's API (the repository's newest 100 releases, server and client together).
async fn from_api(http: &reqwest::Client) -> Option<(String, (u64, u64, u64))> {
    let releases: serde_json::Value = http
        .get(format!(
            "https://api.github.com/repos/{}/releases?per_page=100",
            repo()
        ))
        .header("accept", "application/vnd.github+json")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    newest_client(&releases)
}

/// Installs release `tag` into `dir`; whether it did.
#[cfg(not(windows))]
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
    let repo = repo();
    let mut sh = Command::new("sh");
    sh.args(["-c", &script]);
    // By both names: the plugin's copy of install.sh may be from before the rename, and read only the old.
    for (name, value) in [
        (crate::settings::VERSION.name(), OsStr::new(tag)),
        ("AMPUP_MEMORY_INSTALL", OsStr::new("client")),
        ("AMPUP_MEMORY_REPO", OsStr::new(&repo)),
        (crate::settings::CLIENT_REPO.name(), OsStr::new(&repo)),
        (crate::settings::INSTALL_DIR.name(), dir.as_os_str()),
    ] {
        sh.env(name, value);
        sh.env(crate::naming::old_env_name(name).as_ref(), value);
    }
    sh.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The client binary an install left in `dir`: `ampup-memory-client`, with `memstore-client` a link to it, from an
/// install.sh since the rename; `memstore-client` alone, a file, from one before it (the plugin's older copy, which
/// installs the release's `memstore-client` archive).
fn installed(dir: &Path) -> PathBuf {
    let old = dir.join(crate::naming::OLD_CLIENT_BIN);
    match std::fs::symlink_metadata(&old) {
        Ok(m) if m.is_file() => old,
        _ => dir.join(format!(
            "{}{}",
            crate::naming::CLIENT_BIN,
            std::env::consts::EXE_SUFFIX
        )),
    }
}

/// Checks for a newer client release than `current` and installs it over this binary; the binary installed, if it
/// did.
pub async fn now(current: &str) -> Option<PathBuf> {
    if !enabled(current) {
        return None;
    }
    let stamp = stamp();
    if let Some(d) = stamp.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(&stamp, b"");
    // A server release's client (`v0.2.41`) is the client release it was built beside ([`crate::naming::CLIENT_BASE`]).
    let mine = match crate::naming::CLIENT_BASE {
        "" => version(current),
        base => version(base),
    };
    let tag = latest(mine).await?;
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    #[cfg(windows)]
    let done = windows::install(&tag, dir).await;
    #[cfg(not(windows))]
    let done = install(&tag, dir);
    done.then(|| installed(dir))
}

/// Windows has no `sh` an agent's hook can count on (Git for Windows puts only its `cmd` directory on PATH), and
/// install.sh at the repository's root installs for macOS and Linux only: there the client installs a release itself,
/// as the plugin's install.sh does under Git Bash. It downloads the release's archive and checksum, unpacks the
/// archive with Windows' own `tar.exe`, and moves the program in: Windows won't replace a running program, but it
/// will rename it, so the running one moves aside first (removed now where nothing runs it, else at the next update).
#[cfg(windows)]
mod windows {
    use sha2::Digest;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// The only Windows build: Windows on Arm runs it emulated.
    const ASSET: &str = "ampup-memory-client-x86_64-pc-windows-msvc.tar.gz";

    pub async fn install(tag: &str, dir: &Path) -> bool {
        let staging = dir.join(format!(".ampup-memory-update-{}", std::process::id()));
        let done = fetch_and_place(tag, dir, &staging).await.is_some();
        let _ = std::fs::remove_dir_all(&staging);
        done
    }

    async fn fetch_and_place(tag: &str, dir: &Path, staging: &Path) -> Option<()> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(300))
            .user_agent(crate::naming::CLIENT_BIN)
            .build()
            .ok()?;
        let base = format!(
            "https://github.com/{}/releases/download/{tag}",
            super::repo()
        );
        let get = |name: String| {
            let http = http.clone();
            async move {
                http.get(name)
                    .send()
                    .await
                    .ok()?
                    .error_for_status()
                    .ok()?
                    .bytes()
                    .await
                    .ok()
            }
        };
        let archive = get(format!("{base}/{ASSET}")).await?;
        let sum = get(format!("{base}/{ASSET}.sha256")).await?;
        // The checksum file names the archive as it was built: compare the hashes alone.
        let want = String::from_utf8_lossy(&sum)
            .split_whitespace()
            .next()?
            .to_ascii_lowercase();
        let got: String = sha2::Sha256::digest(&archive)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if want != got {
            return None;
        }
        // Missing from a release from before signing: `signed_ok` takes that only from one.
        let sig = get(format!("{base}/{ASSET}.sig")).await;
        if !super::signed_ok(tag, &archive, sig.as_deref()) {
            return None;
        }
        std::fs::create_dir_all(staging).ok()?;
        let packed = staging.join(ASSET);
        std::fs::write(&packed, &archive).ok()?;
        let tar = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("System32").join("tar.exe"))
            .filter(|t| t.is_file())
            .unwrap_or_else(|| PathBuf::from("tar.exe"));
        let unpacked = std::process::Command::new(tar)
            .arg("-xzf")
            .arg(&packed)
            .arg("-C")
            .arg(staging)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        let exe = format!("{}.exe", crate::naming::CLIENT_BIN);
        let new = staging.join(&exe);
        if !unpacked.success() || !new.is_file() {
            return None;
        }
        let target = dir.join(&exe);
        // A program moved aside by an earlier update: gone once nothing runs it.
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with(&format!("{}.old-", crate::naming::CLIENT_BIN)) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let aside = dir.join(format!(
            "{}.old-{}.exe",
            crate::naming::CLIENT_BIN,
            std::process::id()
        ));
        let moved = target.is_file() && std::fs::rename(&target, &aside).is_ok();
        if std::fs::rename(&new, &target).is_err() {
            if moved {
                let _ = std::fs::rename(&aside, &target);
            }
            return None;
        }
        if moved {
            let _ = std::fs::remove_file(&aside);
        }
        Some(())
    }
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
        let _ = crate::hook::spawn_detached(
            Command::new(exe)
                .arg("update")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        );
    }
}

/// Before a sign-in: updates, and where it did, runs the new binary with the same arguments in this one's place.
pub async fn before_sign_in(current: &str) {
    let Some(new) = now(current).await else {
        return;
    };
    #[cfg(unix)]
    let err = {
        use std::os::unix::process::CommandExt;
        Command::new(new)
            .args(std::env::args_os().skip(1))
            .env(UPDATED, current)
            .exec()
    };
    // Windows has no exec: the new binary runs in this one's place, and this one ends as it does.
    #[cfg(not(unix))]
    let err = match Command::new(new)
        .args(std::env::args_os().skip(1))
        .env(UPDATED, current)
        .status()
    {
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) => e,
    };
    // Couldn't run it: carry on with this one.
    eprintln!(
        "updated {}, but couldn't run it: {err}",
        crate::naming::CLIENT_BIN
    );
}
