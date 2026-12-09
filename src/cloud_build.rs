//! The cloud build, for a slim one (built without the `cloud` feature: the release's own binary, which install.sh
//! installs and the PyPI wheel carries) asked to reach cloud storage. The slim build serves a local store
//! (`serve --local`) whole; catalogs and indexes in Cloud Storage, S3 or Azure (`AMPUP_MEMORY_PLATFORM` gcp, snowflake,
//! databricks or rest, or a gs://, s3:// or abfss:// location) need the storage backends it leaves out. Then, before
//! anything else runs, it fetches the cloud build of its own release (`ampup-memory-cloud-<target>.tar.gz` from the
//! GitHub release), refuses it unless its sha256 is the one the release publishes beside it, keeps it in
//! `~/.ampup-memory/cloud/<version>/`, and runs it in its place with the same arguments and environment. Later runs
//! run that binary straight away.
//!
//! - `AMPUP_MEMORY_CLOUD_BIN`: a cloud build to run instead (one built from a checkout: `cargo build --release`).
//! - `AMPUP_MEMORY_CLOUD_URL`: where the archive and its `.sha256` are fetched from instead of the release (a mirror).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// The schemes of the cloud object stores only the cloud build can open.
const CLOUD_SCHEMES: [&str; 8] = [
    "gs://", "gcs://", "s3://", "s3a://", "abfs://", "abfss://", "az://", "azure://",
];

/// What asks for cloud storage in this process's settings or arguments, if anything does.
pub fn needed() -> Option<String> {
    // A command run on a local store (`serve --local`, `--local <dir>`) opens no catalog the platform names.
    let local = std::env::args()
        .skip(1)
        .any(|a| a == "--local" || a.starts_with("--local="));
    if let Ok(p) = std::env::var("AMPUP_MEMORY_PLATFORM")
        && !local
        && !p.is_empty()
        && p != "local"
    {
        return Some(format!("AMPUP_MEMORY_PLATFORM={p}"));
    }
    let cloud = |v: &str| CLOUD_SCHEMES.iter().any(|s| v.trim().starts_with(s));
    let mut vars: Vec<(String, String)> = std::env::vars()
        .filter(|(k, v)| k.starts_with("AMPUP_MEMORY_") && cloud(v))
        .collect();
    vars.sort();
    if let Some((k, v)) = vars.into_iter().next() {
        return Some(format!("{k}={v}"));
    }
    std::env::args().skip(1).find(|a| cloud(a))
}

/// Runs the cloud build in this process's place when [`needed`] says so; returns only when it isn't needed. Exits
/// with a message where the cloud build can't be had.
pub fn exec_if_needed() {
    let Some(why) = needed() else {
        return;
    };
    let bin = match locate(&why) {
        Ok(bin) => bin,
        Err(e) => {
            eprintln!(
                "ampup-memory: {why} needs cloud storage, which this build of ampup-memory leaves out (the slim \
                 build install.sh and PyPI ship), and the cloud build couldn't be had: {e:#}"
            );
            std::process::exit(1);
        }
    };
    let mut cmd = std::process::Command::new(&bin);
    cmd.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        eprintln!("ampup-memory: run {}: {e}", bin.display());
        std::process::exit(1);
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("ampup-memory: run {}: {e}", bin.display());
            std::process::exit(1);
        }
    }
}

/// The target this was built for (`aarch64-apple-darwin`), as the release names its archives.
const TARGET: &str = env!("AMPUP_MEMORY_TARGET");

/// Whether `version` is a release's tag (`v0.2.37`, `v0.3.0-rc.1`), not a build from a checkout (`v0.2.37-4-g1a2b3c4`)
/// or the crate's version.
fn is_release(version: &str) -> bool {
    version.starts_with('v')
        && !version.rsplit('-').next().is_some_and(|tail| {
            tail.len() > 1
                && tail.starts_with('g')
                && tail[1..].chars().all(|c| c.is_ascii_hexdigit())
        })
}

/// The cloud build's binary: `AMPUP_MEMORY_CLOUD_BIN`, else the one fetched before, else fetched now.
fn locate(why: &str) -> Result<PathBuf> {
    if let Some(own) = std::env::var_os("AMPUP_MEMORY_CLOUD_BIN").filter(|v| !v.is_empty()) {
        return Ok(own.into());
    }
    let version = memstore_client::naming::SERVER_VERSION;
    let mirror = std::env::var("AMPUP_MEMORY_CLOUD_URL")
        .ok()
        .filter(|v| !v.trim().is_empty());
    if mirror.is_none() && !is_release(version) {
        bail!(
            "{version} is a build from a checkout, with no release to fetch the cloud build from: build one with the \
             default features (`cargo build --release`), or name one with AMPUP_MEMORY_CLOUD_BIN"
        );
    }
    let dir = memstore_client::naming::state_dir()
        .join("cloud")
        .join(version);
    let bin = dir.join("ampup-memory");
    if bin.is_file() {
        return Ok(bin);
    }
    let base = mirror.unwrap_or_else(|| {
        format!("https://github.com/A79-ai/ampup-memory/releases/download/{version}")
    });
    let url = format!(
        "{}/ampup-memory-cloud-{TARGET}.tar.gz",
        base.trim_end_matches('/')
    );
    eprintln!(
        "ampup-memory: {why} needs cloud storage, which this build leaves out: downloading the cloud build {version} \
         (about 120 MB), once, from {url} into {}",
        dir.display()
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (sum, archive) = rt.block_on(async {
        let sum = fetch(&format!("{url}.sha256")).await?;
        anyhow::Ok((sum, fetch(&url).await?))
    })?;
    // `<sha256>  <name>`, as sha256sum and shasum write it.
    let want = String::from_utf8_lossy(&sum)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if want.len() != 64 || !want.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("{url}.sha256 holds no sha256: refused");
    }
    let got: String = <sha2::Sha256 as sha2::Digest>::digest(&archive)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if got != want {
        bail!("{url} has sha256 {got}, but the release says {want}: refused");
    }
    unpack(&archive, &bin)?;
    Ok(bin)
}

async fn fetch(url: &str) -> Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(20))
        .timeout(std::time::Duration::from_secs(900))
        .build()?;
    let r = client
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .with_context(|| format!("download {url}"))?;
    Ok(r.bytes()
        .await
        .with_context(|| format!("download {url}"))?
        .to_vec())
}

/// The archive's `ampup-memory` (at its top) written to `to` whole: a temp file beside it, renamed into place.
fn unpack(archive: &[u8], to: &Path) -> Result<()> {
    use std::io::Read;
    let dir = to.parent().context("binary path has no directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in tar.entries()? {
        let mut entry = entry?;
        if entry.path()?.as_ref() != Path::new("ampup-memory")
            || !entry.header().entry_type().is_file()
        {
            continue;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        let tmp = dir.join(format!(".ampup-memory.{}", std::process::id()));
        std::fs::write(&tmp, &bytes).with_context(|| format!("write {}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&tmp, to).with_context(|| format!("move into {}", to.display()))?;
        return Ok(());
    }
    bail!("the cloud build's archive has no ampup-memory")
}
