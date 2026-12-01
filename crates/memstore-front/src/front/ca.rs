//! The built-in local CA, for the home network. Here only what the rest of the front asks of it: whether one
//! exists in the data directory (`front/ca/`, made by `ca init`), and this machine's local name, which `connect`
//! prints the URL with. Creating it, its leaf and `ca export` come with the front's TLS listener.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

const ROOT_PEM: &str = "root.pem";
const ROOT_KEY: &str = "root.key";

fn ca_dir(dir: &Path) -> PathBuf {
    dir.join(super::FRONT_DIR).join("ca")
}

pub fn exists(dir: &Path) -> bool {
    ca_dir(dir).join(ROOT_PEM).is_file() && ca_dir(dir).join(ROOT_KEY).is_file()
}

/// This machine's local host name (what `<name>.local` answers to on the network), lower-case.
pub fn local_name() -> String {
    let from = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let raw = if cfg!(target_os = "macos") {
        from("/usr/sbin/scutil", &["--get", "LocalHostName"])
    } else {
        None
    }
    .or_else(|| from("hostname", &[]))
    .unwrap_or_else(|| "ampup-memory".into());
    let first = raw.split('.').next().unwrap_or(&raw);
    clean_name(first).unwrap_or_else(|_| "ampup-memory".into())
}

/// A host label: letters, digits and dashes, lower-case, without `.local`.
pub fn clean_name(n: &str) -> Result<String> {
    let n = n.trim().trim_end_matches('.').to_ascii_lowercase();
    let n = n.strip_suffix(".local").unwrap_or(&n).to_string();
    if n.is_empty()
        || n.len() > 63
        || n.starts_with('-')
        || n.ends_with('-')
        || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        bail!("{n:?} isn't a host name: letters, digits and dashes (it is served as <name>.local)");
    }
    Ok(n)
}
