use std::path::{Path, PathBuf};

/// The Studio's sources, from the repository's root.
const STUDIO: &str = "clients/studio";

/// The repository's root, where the workspace's manifest and lock file are: two levels above this crate
/// (`crates/memstore`).
fn repo_root() -> PathBuf {
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root = dir.join("../..");
    root.canonicalize().unwrap_or(root)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    studio();
    build_id();
    // The target, as the release names its archives: a slim build fetches the cloud build's (src/cloud_build.rs).
    println!(
        "cargo:rustc-env=AMPUP_MEMORY_TARGET={}",
        std::env::var("TARGET").expect("TARGET")
    );
    release_link_args();
    // The `dylib` feature (dev builds) links the dependencies, and with them Rust's std, dynamically. Cargo puts
    // std's directory on the library path for `cargo run` and `cargo test`; this rpath lets the binaries run outside
    // cargo too.
    if std::env::var_os("CARGO_FEATURE_DYLIB").is_none() {
        return;
    }
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let out = std::process::Command::new(rustc)
        .args(["--print", "target-libdir"])
        .output()
        .expect("rustc --print target-libdir");
    let dir = String::from_utf8(out.stdout).expect("target-libdir is UTF-8");
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dir.trim());
}

/// A release build for macOS exports no symbols. ld64 exports every global symbol of an executable, about 140,000
/// Rust symbols here: a 16.5 MB export trie, 9% of the stripped binary, which `strip` empties but doesn't remove.
/// Nothing loads this binary as a library or looks its symbols up (ONNX Runtime is loaded *by* it), and backtraces
/// read the symbol table, not the trie. Release builds only, and only this crate's binaries.
fn release_link_args() {
    if std::env::var("PROFILE").as_deref() == Ok("release")
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos")
    {
        println!("cargo:rustc-link-arg-bins=-Wl,-no_exported_symbols");
    }
}

/// `AMPUP_MEMORY_BUILD_ID`: a hash of the sources this binary is built from (every crate under `crates`, the
/// workspace's manifest and the lock file: paths and contents). Two binaries built from different code differ, so
/// what one worked out and stored for others (a shared Home answer, `memstore::shared_answers::Last`) is never taken
/// by the other: a deploy that changes what readers may see doesn't serve the answers of the build before it.
/// Without git, which an image build may not have. This crate's `tests` aren't in it, so editing a test doesn't
/// rebuild the server.
fn build_id() {
    use std::hash::{Hash, Hasher};
    let root = repo_root();
    let mut tops: Vec<PathBuf> = std::fs::read_dir(root.join("crates"))
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    tops.sort();
    // This crate is watched as its parts, `tests` left out; the others whole.
    let this = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let this = this.canonicalize().unwrap_or(this);
    let mut watched = Vec::new();
    for top in tops {
        if top
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        {
            continue;
        }
        if top.canonicalize().is_ok_and(|t| t == this) {
            watched.extend(["src", "schemas", "build.rs", "Cargo.toml"].map(|f| top.join(f)));
        } else {
            watched.push(top);
        }
    }
    watched.extend(["Cargo.toml", "Cargo.lock"].map(|f| root.join(f)));
    let mut files = Vec::new();
    for path in watched {
        if path.is_dir() {
            println!("cargo:rerun-if-changed={}", path.display());
            sources(&path, &mut files);
        } else if path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
            files.push(path);
        }
    }
    files.sort();
    // Two hashers keyed apart: 128 bits.
    let (mut a, mut b) = (
        std::collections::hash_map::DefaultHasher::new(),
        std::collections::hash_map::DefaultHasher::new(),
    );
    b.write_u8(1);
    for f in &files {
        let rel = f
            .strip_prefix(&root)
            .unwrap_or(f)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = std::fs::read(f).unwrap_or_default();
        for h in [&mut a, &mut b] {
            rel.hash(h);
            bytes.hash(h);
        }
    }
    println!(
        "cargo:rustc-env=AMPUP_MEMORY_BUILD_ID={:016x}{:016x}",
        a.finish(),
        b.finish()
    );
}

/// Every file under `dir` but build output (`target`) and dotfiles.
fn sources(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name == "target" || name == "node_modules" {
            continue;
        }
        if path.is_dir() {
            sources(&path, files);
        } else {
            files.push(path);
        }
    }
}

/// The Studio (`clients/studio/`, a web app built with Node into `clients/studio/dist`), embedded in the binary:
/// OUT_DIR/studio.rs lists every file of `clients/studio/dist` by its path there, each `include_bytes!`'d, for
/// `src/server/studio.rs`. Cargo never needs Node: without a build the list is empty and `/studio/` says how to make
/// one.
///
/// What Cargo watches to run this again: `clients/studio/dist` once it exists (a new build replaces its files), else
/// `clients/studio` (where the build appears). Never a path that doesn't exist, which Cargo would take as changed on
/// every build.
fn studio() {
    let studio = repo_root().join(STUDIO);
    let dist = studio.join("dist");
    let mut files = Vec::new();
    if dist.join("index.html").is_file() {
        println!("cargo:rerun-if-changed={}", dist.display());
        walk(&dist, &dist, &mut files);
        files.sort();
    } else if dist.exists() {
        // A build under way, or one that failed: watched, and served as no build.
        println!("cargo:rerun-if-changed={}", dist.display());
    } else if studio.is_dir() {
        println!("cargo:rerun-if-changed={}", studio.display());
    }
    let mut code = String::from(
        "// Generated by build.rs from clients/studio/dist.\npub(super) static FILES: &[(&str, &[u8])] = &[\n",
    );
    for (name, path) in &files {
        code.push_str(&format!("    ({name:?}, include_bytes!({path:?})),\n"));
    }
    code.push_str("];\n");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("studio.rs");
    // Unchanged contents aren't written again, so nothing that includes them rebuilds for it.
    if std::fs::read_to_string(&out).ok().as_deref() != Some(code.as_str()) {
        std::fs::write(&out, code).expect("write OUT_DIR/studio.rs");
    }
}

/// Every file under `dir`, as (its path under `base` with `/` separators, its absolute path). Dotfiles are left out.
fn walk(base: &Path, dir: &Path, files: &mut Vec<(String, String)>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for e in entries {
        let e = e.expect("a clients/studio/dist entry");
        let path = e.path();
        if e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if path.is_dir() {
            walk(base, &path, files);
        } else {
            let name = path.strip_prefix(base).expect("under clients/studio/dist");
            let name = name
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            files.push((name, path.display().to_string()));
        }
    }
}
