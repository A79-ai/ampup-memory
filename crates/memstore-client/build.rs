//! Embeds the plugins `ampup-memory-client hooks install` writes into OpenCode's, Kilo Code's and Amp's plugin
//! directories (`clients/plugins/integrations/<agent>/ampup-memory.ts`), where the checkout has them: a build
//! without one says so when asked to install it. Also names the versions `--version` says ([`versions`]), and builds
//! the Linux client's stand-in for a missing libatomic ([`libatomic`]).

use std::path::Path;

fn main() {
    versions();
    libatomic();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../clients/plugins");
    let integrations = root.join("integrations");
    // Only paths that exist: cargo takes a missing one as changed, and would build the client again every time.
    // A directory counts as changed when anything under it does, so `clients/plugins/` stands in until
    // `integrations/` is there.
    let watched = if integrations.is_dir() {
        &integrations
    } else {
        &root
    };
    if watched.exists() {
        println!("cargo:rerun-if-changed={}", watched.display());
    }
    let mut out = String::new();
    for (name, agent) in [("OPENCODE", "opencode"), ("KILO", "kilo"), ("AMP", "amp")] {
        let file = integrations.join(agent).join("ampup-memory.ts");
        out.push_str(&match file.canonicalize() {
            Ok(p) => format!(
                "pub const {name}: Option<&str> = Some(include_str!({:?}));\n",
                p
            ),
            Err(_) => format!("pub const {name}: Option<&str> = None;\n"),
        });
    }
    let dest = Path::new(&std::env::var("OUT_DIR").unwrap()).join("plugins.rs");
    std::fs::write(dest, out).unwrap();
}

/// `assets/libatomic.c` as a shared library at `OUT_DIR/libatomic.so.1`, which src/usage.rs carries on Linux.
fn libatomic() {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    println!("cargo:rerun-if-changed=assets/libatomic.c");
    println!("cargo:rerun-if-changed=assets/libatomic.map");
    if env("CARGO_CFG_TARGET_OS") != "linux" {
        return;
    }
    let mut c = cc::Build::new();
    c.opt_level(2).debug(false).pic(true);
    if env("CARGO_CFG_TARGET_ARCH") == "aarch64" {
        // Else GCC calls helpers of its own library, which this isn't linked with.
        c.flag("-mno-outline-atomics");
    }
    let built = (c.get_compiler().to_command())
        .args(["-shared", "-nostdlib", "-fno-stack-protector"])
        .args([
            "-Wl,-soname,libatomic.so.1",
            "-Wl,--version-script=assets/libatomic.map",
            "-o",
        ])
        .arg(Path::new(&env("OUT_DIR")).join("libatomic.so.1"))
        .arg("assets/libatomic.c")
        .status()
        .expect("a C compiler");
    assert!(built.success(), "assets/libatomic.c: {built}");
}

/// What `ampup-memory --version` and `ampup-memory-client --version` say, as `AMPUP_MEMORY_SERVER_VERSION` and
/// `AMPUP_MEMORY_CLIENT_VERSION` (`naming::SERVER_VERSION`, `naming::CLIENT_VERSION`):
/// - the release the release workflow builds, from its tag (`AMPUP_MEMORY_RELEASE`: `v0.2.23`, `v0.1.35`), both;
/// - else, for a release build from a checkout, where it is since the last release of its kind (`git describe`
///   against the `v*` tags for the server, the `client-v*` ones for the client): `v0.2.23-4-g1a2b3c4`. Always with
///   the `-N-g<commit>` tail, even on the tagged commit, so the client's updater never takes it for a release;
/// - else the crate's version. A debug build doesn't ask git: a commit would change it and rebuild everything.
fn versions() {
    for var in ["AMPUP_MEMORY_RELEASE", "MEMSTORE_RELEASE"] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    let release = ["AMPUP_MEMORY_RELEASE", "MEMSTORE_RELEASE"]
        .into_iter()
        .find_map(|v| std::env::var(v).ok().filter(|v| !v.trim().is_empty()));
    let crate_version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let checkout = release.is_none() && std::env::var("PROFILE").as_deref() == Ok("release");
    if checkout {
        watch_head();
    }
    for (var, tags) in [
        ("AMPUP_MEMORY_SERVER_VERSION", "v"),
        ("AMPUP_MEMORY_CLIENT_VERSION", "client-v"),
    ] {
        let version = release
            .clone()
            .or_else(|| checkout.then(|| described(tags)).flatten())
            .unwrap_or_else(|| crate_version.clone());
        println!("cargo:rustc-env={var}={version}");
    }
    // A server release's client carries the server's version, above every client release's: the client release it
    // stands for is the newest one out when it was built, which the release workflow names, so it updates once a
    // newer one is out (`naming::CLIENT_BASE`).
    println!("cargo:rerun-if-env-changed=AMPUP_MEMORY_CLIENT_BASE");
    let base = std::env::var("AMPUP_MEMORY_CLIENT_BASE").unwrap_or_default();
    println!("cargo:rustc-env=AMPUP_MEMORY_CLIENT_BASE={}", base.trim());
}

/// `git describe` of HEAD against the tags `<tags><digit>...`, less the `client-` of a client tag; None without git,
/// a checkout or such a tag (a shallow clone has none).
fn described(tags: &str) -> Option<String> {
    let out = git(&[
        "describe",
        "--tags",
        "--long",
        "--abbrev=7",
        "--match",
        &format!("{tags}[0-9]*"),
        "HEAD",
    ])?;
    let v = out.strip_prefix("client-").unwrap_or(&out);
    (v.starts_with('v') && !v.contains(char::is_whitespace)).then(|| v.to_string())
}

/// Run the description again when HEAD moves or a tag comes: HEAD, the branch it is on and the tags (only paths that
/// exist: cargo takes a missing one as changed every time).
fn watch_head() {
    let (Some(git_dir), Some(common)) = (
        git(&["rev-parse", "--absolute-git-dir"]),
        git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]),
    ) else {
        return;
    };
    let (git_dir, common) = (Path::new(&git_dir), Path::new(&common));
    let mut watched = vec![
        git_dir.join("HEAD"),
        common.join("packed-refs"),
        common.join("refs/tags"),
    ];
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watched.push(common.join(branch));
    }
    for p in watched.iter().filter(|p| p.exists()) {
        println!("cargo:rerun-if-changed={}", p.display());
    }
}

fn git(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}
