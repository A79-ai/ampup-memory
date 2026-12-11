//! ONNX Runtime for the local embedder, loaded at run time (the `ort-dynamic` feature, which the release's slim
//! binary is built with): ONNX Runtime is ~18 MB of a binary that links it, and only someone embedding with the local
//! model needs it. On the first local embedding it is downloaded from Microsoft's release of the version ort is built
//! for ([`VERSION`], tools/packaging/licenses/onnxruntime/VERSION), refused unless its sha256 is the one pinned here, and kept in
//! `~/.ampup-memory/onnxruntime/<version>/`; every later start loads it from there with no network. Until it loads
//! (no network yet, or `HF_HUB_OFFLINE` set), searches rank by keyword alone, as they do while the model itself
//! isn't fetched (`super::embed`).
//!
//! `ORT_DYLIB_PATH` names a library of one's own instead (ort reads the same variable): nothing is downloaded.
//! `AMPUP_MEMORY_ORT_URL` is where the archive is fetched from instead of github.com (a mirror); its sha256 must
//! still be the pinned one.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// The ONNX Runtime release ort 2.0.0-rc.13 is built for (tools/packaging/licenses/onnxruntime/VERSION, which
/// .github/scripts/third-party-notices.sh checks against what ort downloads for a static build).
pub const VERSION: &str = "1.28.0";

/// One platform's archive in Microsoft's release: its name, its sha256 (the digest GitHub lists for the asset), and
/// the library in it.
struct Dist {
    asset: &'static str,
    sha256: &'static str,
    lib: &'static str,
}

/// This platform's archive. Microsoft builds none for Intel macOS, whose release keeps ONNX Runtime linked in
/// (`ort-static`).
fn dist() -> Option<Dist> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some(Dist {
            asset: "onnxruntime-osx-arm64-1.28.0.tgz",
            sha256: "1268b359718099bde2cedb55787f182a130067bc4f31e8c88478c445b850d3d8",
            lib: "libonnxruntime.1.28.0.dylib",
        })
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(Dist {
            asset: "onnxruntime-linux-x64-1.28.0.tgz",
            sha256: "a3e1b79d7bb1bf09696ce675f49e4064e6c81f6202b8225624fff0e93f8d6407",
            lib: "libonnxruntime.so.1.28.0",
        })
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some(Dist {
            asset: "onnxruntime-linux-aarch64-1.28.0.tgz",
            sha256: "e15ff8b5d85afe6c144d97c6fd432254bf76a219daaf17658087d6ecb3e8f0bb",
            lib: "libonnxruntime.so.1.28.0",
        })
    } else {
        None
    }
}

/// Where the downloaded library is kept: `~/.ampup-memory/onnxruntime/<version>/`.
pub fn dir() -> PathBuf {
    memstore_client::naming::state_dir()
        .join("onnxruntime")
        .join(VERSION)
}

/// The library ort loads, downloading it first if it isn't here yet (unless `offline`). Blocking: called on the
/// embedder's blocking thread, inside the runtime.
pub fn ensure(offline: bool) -> Result<PathBuf> {
    if let Some(own) = std::env::var_os("ORT_DYLIB_PATH").filter(|v| !v.is_empty()) {
        return Ok(own.into());
    }
    let Some(dist) = dist() else {
        bail!(
            "no ONNX Runtime {VERSION} download for this platform: set ORT_DYLIB_PATH to an ONNX Runtime {VERSION} \
             library, or use an embeddings API (AMPUP_MEMORY_EMBED)"
        );
    };
    let lib = dir().join(dist.lib);
    if lib.is_file() {
        return Ok(lib);
    }
    if offline {
        bail!(
            "ONNX Runtime isn't in {} and HF_HUB_OFFLINE is set",
            dir().display()
        );
    }
    let base = std::env::var("AMPUP_MEMORY_ORT_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| {
            format!("https://github.com/microsoft/onnxruntime/releases/download/v{VERSION}")
        });
    let url = format!("{}/{}", base.trim_end_matches('/'), dist.asset);
    eprintln!(
        "ampup-memory: downloading ONNX Runtime {VERSION} for the local embedding model, once, from {url} into {}",
        dir().display()
    );
    let archive = tokio::runtime::Handle::current()
        .block_on(fetch(&url))
        .with_context(|| format!("download {url}"))?;
    let got = hex(&<sha2::Sha256 as sha2::Digest>::digest(&archive));
    if got != dist.sha256 {
        bail!(
            "{url} has sha256 {got}, not ONNX Runtime {VERSION}'s {}: refused",
            dist.sha256
        );
    }
    unpack(&archive, dist.lib, &lib)?;
    Ok(lib)
}

async fn fetch(url: &str) -> Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(20))
        .timeout(std::time::Duration::from_secs(600))
        .build()?;
    let r = client.get(url).send().await?.error_for_status()?;
    Ok(r.bytes().await?.to_vec())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `name` (the library, under the archive's `lib/`) out of the gzipped tar `archive`, written to `to` whole: a
/// temp file beside it, renamed into place, so a load never finds half a library.
fn unpack(archive: &[u8], name: &str, to: &Path) -> Result<()> {
    let dir = to.parent().context("library path has no directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let in_lib = path.parent().and_then(Path::file_name) == Some("lib".as_ref());
        if !in_lib
            || path.file_name() != Some(name.as_ref())
            || !entry.header().entry_type().is_file()
        {
            continue;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        let tmp = dir.join(format!(".{name}.{}", std::process::id()));
        std::fs::write(&tmp, &bytes).with_context(|| format!("write {}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&tmp, to).with_context(|| format!("move into {}", to.display()))?;
        return Ok(());
    }
    bail!("the ONNX Runtime archive has no lib/{name}")
}

/// Points ort at the library ([`ensure`]), once per process: ort then loads it on its first use.
pub fn init(offline: bool) -> Result<()> {
    static DONE: parking_lot::Mutex<bool> = parking_lot::Mutex::new(false);
    let mut done = DONE.lock();
    if *done {
        return Ok(());
    }
    let lib = ensure(offline)?;
    // Loads it now (and checks its version); the environment ort builds on first use is its default either way.
    let _ = ort::init_from(&lib)
        .map_err(|e| anyhow::anyhow!("load ONNX Runtime from {}: {e}", lib.display()))?
        .commit();
    *done = true;
    Ok(())
}
