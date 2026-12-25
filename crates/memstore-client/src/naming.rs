//! The product's names, and the old ones that keep working. The product is AmpUp Memory: its command is
//! `ampup-memory` (the store and server) and `ampup-memory-client` (what a person's machine runs), its settings are
//! `AMPUP_MEMORY_*` variables, and a machine keeps its contexts and sign-ins in `~/.ampup-memory`. Before, all of
//! these were memstore's: `memstore`, `memstore-client`, `MEMSTORE_*` and `~/.memstore`, and those still work:
//!
//! - the release archives, install.sh and the images put a `memstore` (and `memstore-client`) link beside the
//!   binary, which behaves the same under either name;
//! - [`startup`], first thing in each binary's `main`, reads every `MEMSTORE_X` as `AMPUP_MEMORY_X` (the new
//!   name wins where both are set), says once which old names it read or overrode (not one set to the new
//!   name's value), and moves an old `~/.memstore` to `~/.ampup-memory`, leaving a link where it was.
//!
//! So everything else reads only the new names. CI refuses `"MEMSTORE_…"` outside the few places listed in
//! `.github/scripts/old-env-names.sh`: this module, and the names other programs (an engine image older than
//! this one, the control plane) read or write.
//!
//! Crate names, Rust paths, metric names, HTTP headers and routes, catalog namespaces and the API key prefix
//! keep memstore's name: they are interfaces, not what a person types.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// What the product is called in what a person reads.
pub const PRODUCT: &str = "AmpUp Memory";
/// The store and server's command.
pub const BIN: &str = "ampup-memory";
/// The client's command.
pub const CLIENT_BIN: &str = "ampup-memory-client";
/// The store and server's command before the rename: a link to [`BIN`] where it is installed.
pub const OLD_BIN: &str = "memstore";
/// The client's command before the rename: a link to [`CLIENT_BIN`] where it is installed (removed in a later
/// release).
pub const OLD_CLIENT_BIN: &str = "memstore-client";
/// The name the MCP server gives itself (`serverInfo`) and the installers give its entries in agents' configs.
pub const MCP_SERVER: &str = "ampup-memory";
/// What the MCP server's entries were called before: installing replaces them, uninstalling removes them.
pub const OLD_MCP_SERVERS: [&str; 2] = ["memstore", "ampup-enterprise-brain"];
/// Every setting's prefix.
pub const ENV_PREFIX: &str = "AMPUP_MEMORY_";
/// Every setting's prefix before the rename, still read ([`startup`]).
pub const OLD_ENV_PREFIX: &str = "MEMSTORE_";
/// A machine's state directory under `$HOME`: contexts, sign-ins, a local store, a deployment's credential.
pub const STATE_DIR: &str = ".ampup-memory";
/// The state directory before the rename: moved to [`STATE_DIR`] on first run, a link to it left here.
pub const OLD_STATE_DIR: &str = ".memstore";

/// What `ampup-memory --version` says: the release this was built as (`v0.2.23`, from the release workflow's
/// `AMPUP_MEMORY_RELEASE`, or `MEMSTORE_RELEASE` from one not yet renamed), else for a release build from a checkout
/// where it is since the server's last release (`v0.2.23-4-g1a2b3c4`), else the crate's version (build.rs).
pub const SERVER_VERSION: &str = env!("AMPUP_MEMORY_SERVER_VERSION");
/// What `ampup-memory-client --version` says: as [`SERVER_VERSION`], since the client's last release
/// (`v0.1.35-2-g1a2b3c4`) for a build from a checkout.
pub const CLIENT_VERSION: &str = env!("AMPUP_MEMORY_CLIENT_VERSION");
/// In a server release's client, the newest client release out when it was built (`v0.1.56`), which it updates
/// from as if it were that one; empty in any other build (build.rs).
pub const CLIENT_BASE: &str = env!("AMPUP_MEMORY_CLIENT_BASE");

/// The current name of setting `name`: `MEMSTORE_X` is `AMPUP_MEMORY_X`; any other name is itself.
pub fn env_name(name: &str) -> Cow<'_, str> {
    match name.strip_prefix(OLD_ENV_PREFIX) {
        Some(rest) if !rest.is_empty() => Cow::Owned(format!("{ENV_PREFIX}{rest}")),
        _ => Cow::Borrowed(name),
    }
}

/// The old name of setting `name`: `AMPUP_MEMORY_X` was `MEMSTORE_X`; any other name is itself. For what
/// another program reads by the old name (an engine image from before the rename).
pub fn old_env_name(name: &str) -> Cow<'_, str> {
    match name.strip_prefix(ENV_PREFIX) {
        Some(rest) if !rest.is_empty() => Cow::Owned(format!("{OLD_ENV_PREFIX}{rest}")),
        _ => Cow::Borrowed(name),
    }
}

/// `$HOME/.ampup-memory`.
pub fn state_dir() -> PathBuf {
    home().join(STATE_DIR)
}

fn home() -> PathBuf {
    home_dir().unwrap_or_else(|| ".".into())
}

/// The person's home directory: `HOME`, else on Windows `USERPROFILE`, where a program Claude Code starts directly
/// (the MCP server) finds no `HOME`, while its hooks, run by Git Bash, do. Both name the same directory there.
pub fn home_dir() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let home = var("HOME");
    #[cfg(windows)]
    let home = home.or_else(|| var("USERPROFILE"));
    home.map(PathBuf::from)
}

/// What [`adopt_old_env`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct OldEnv {
    /// Old names read as their new ones.
    pub adopted: Vec<String>,
    /// Old names set beside their new ones to a different value, so not read.
    pub ignored: Vec<String>,
}

impl OldEnv {
    /// The one line a process says about its old names, if it found any.
    pub fn notice(&self) -> Option<String> {
        if self.adopted.is_empty() && self.ignored.is_empty() {
            return None;
        }
        let new = |v: &[String]| {
            v.iter()
                .map(|n| env_name(n).into_owned())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut s = String::from("deprecated: MEMSTORE_* settings are AMPUP_MEMORY_* now;");
        if !self.adopted.is_empty() {
            s.push_str(&format!(
                " read {} as {} (rename them: the old names stop working in a later release)",
                self.adopted.join(", "),
                new(&self.adopted)
            ));
        }
        if !self.ignored.is_empty() {
            s.push_str(&format!(
                "{} ignored {}: {} set too, and the new name wins",
                if self.adopted.is_empty() { "" } else { ";" },
                self.ignored.join(", "),
                new(&self.ignored)
            ));
        }
        Some(s)
    }
}

/// Whether `name` is a variable Kubernetes sets in every container for a Service of its namespace, not a setting:
/// `memstore-dev` is `MEMSTORE_DEV_SERVICE_HOST`, `MEMSTORE_DEV_SERVICE_PORT` (and one for each named port),
/// `MEMSTORE_DEV_PORT` (`tcp://10.0.0.1:80`) and `MEMSTORE_DEV_PORT_80_TCP` (and its `_PROTO`, `_PORT` and `_ADDR`).
fn of_a_service(name: &str, value: &str) -> bool {
    let of_a_port = || {
        name.split("_PORT_").skip(1).any(|rest| {
            let mut parts = rest.split('_');
            parts
                .next()
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                && matches!(parts.next(), Some("TCP" | "UDP" | "SCTP"))
        })
    };
    name.ends_with("_SERVICE_HOST")
        || name.ends_with("_SERVICE_PORT")
        || name.contains("_SERVICE_PORT_")
        || (name.ends_with("_PORT") && value.contains("://"))
        || of_a_port()
}

/// Every `MEMSTORE_X` in this process's environment becomes `AMPUP_MEMORY_X`, unless `AMPUP_MEMORY_X` is set
/// too (the new name wins), and the old name is removed either way: the process, and every process it starts,
/// sees the new names alone. What Kubernetes sets for a Service whose name starts the same is left as it is.
///
/// # Safety
///
/// It writes the environment: call it before any other thread starts (first in `main`, before a runtime).
pub unsafe fn adopt_old_env() -> OldEnv {
    let mut found = OldEnv::default();
    let old: Vec<(String, std::ffi::OsString)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v)))
        .filter(|(k, _)| k.len() > OLD_ENV_PREFIX.len() && k.starts_with(OLD_ENV_PREFIX))
        .filter(|(k, v)| !of_a_service(k, &v.to_string_lossy()))
        .collect();
    for (name, value) in old {
        let new = env_name(&name).into_owned();
        if let Some(current) = std::env::var_os(&new) {
            // The same value under both names is the documented way through the rename (managed settings set
            // both until every machine has moved): nothing is lost, so nothing to say.
            if current != value {
                found.ignored.push(name.clone());
            }
        } else {
            // SAFETY: the caller's: no other thread runs yet.
            unsafe { std::env::set_var(&new, value) };
            found.adopted.push(name.clone());
        }
        // SAFETY: as above.
        unsafe { std::env::remove_var(&name) };
    }
    found.adopted.sort();
    found.ignored.sort();
    let _ = FOUND.set(found.adopted.clone());
    found
}

/// The old names [`adopt_old_env`] read as new ones.
static FOUND: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Whether setting `name` (a new name) came from its old one in this process's environment: for a name another
/// program reads from the same environment (an agent reading its token), which must be given the name it has.
pub fn set_by_old_name(name: &str) -> bool {
    let old = old_env_name(name);
    FOUND.get().is_some_and(|f| f.iter().any(|n| *n == old))
}

/// What [`migrate_state_dir`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Migrated {
    /// Nothing to move: no old directory, or the new one is there already.
    Nothing,
    /// The old directory moved to the new path, with a link to it where it was.
    Moved,
    /// Moved, but the link couldn't be made (the old path is free; nothing is lost).
    MovedNoLink(String),
    /// Couldn't move it (it is still at the old path, and read from there).
    Failed(String),
}

/// Moves `home/.memstore` to `home/.ampup-memory` when the new one doesn't exist and the old one does, and
/// leaves a link at the old path, so an older binary (or a script) that names it still finds everything. Never
/// copies or deletes: one rename, which either happens whole or not at all. Two first runs at once: one rename
/// wins; the other finds the old path gone or a link (a rename can't put a link over a directory) and leaves it.
pub fn migrate_state_dir(home: &Path) -> Migrated {
    let old = home.join(OLD_STATE_DIR);
    let new = home.join(STATE_DIR);
    if std::fs::symlink_metadata(&new).is_ok() {
        return Migrated::Nothing;
    }
    match std::fs::symlink_metadata(&old) {
        // Already a link (to the new one, by an earlier run, or the person's own): leave it.
        Ok(m) if m.file_type().is_symlink() => return Migrated::Nothing,
        Ok(m) if m.is_dir() => {}
        _ => return Migrated::Nothing,
    }
    if let Err(e) = std::fs::rename(&old, &new) {
        // Another first run moved it meanwhile: the new one is there now.
        if std::fs::symlink_metadata(&new).is_ok() {
            return Migrated::Nothing;
        }
        return Migrated::Failed(format!("move {} to {}: {e}", old.display(), new.display()));
    }
    #[cfg(unix)]
    let link = std::os::unix::fs::symlink(STATE_DIR, &old);
    #[cfg(not(unix))]
    let link: std::io::Result<()> = Ok(());
    match link {
        Ok(()) => Migrated::Moved,
        // Another run made it: the same link.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Migrated::Moved,
        Err(e) => {
            Migrated::MovedNoLink(format!("link {} to {}: {e}", old.display(), new.display()))
        }
    }
}

/// Marks every handle this process was given as not to be passed on. A Windows process gets each inheritable handle of
/// the one starting it, whatever its own stdio is set to: a child left running in the background would hold a hook's
/// output open, and a harness that reads it to its end would wait for as long as the child runs. The harness's pipes
/// come here more than once (as this process's stdio, and as the copies the launcher or a shell was given), so all
/// open handles are gone over, not the three alone. A child told to share this one's stdio still does:
/// `Stdio::inherit` hands it copies. Called before any thread starts, so no other start of a process is under way.
#[cfg(windows)]
fn keep_handles() {
    type Handle = *mut std::ffi::c_void;
    const HANDLE_FLAG_INHERIT: u32 = 1;
    /// Values are multiples of 4, given out from the lowest: past this one, none is looked for.
    const LAST: usize = 1 << 16;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn GetProcessHandleCount(process: Handle, count: *mut u32) -> i32;
        fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
    }
    let mut open = 0u32;
    // SAFETY: the pseudo-handle of this process and a count to write to.
    if unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut open) } == 0 {
        return;
    }
    for value in (4..=LAST).step_by(4) {
        if open == 0 {
            break;
        }
        // SAFETY: only changes a flag of a handle this process holds; a value that is none is refused.
        if unsafe { SetHandleInformation(value as Handle, HANDLE_FLAG_INHERIT, 0) } != 0 {
            open -= 1;
        }
    }
}

/// First thing in each binary's `main`: the old settings read as the new ones ([`adopt_old_env`]), those
/// taken away found ([`crate::settings`]) and the old state directory moved ([`migrate_state_dir`]), each saying so once
/// on stderr.
///
/// # Safety
///
/// As [`adopt_old_env`]: before any other thread starts.
pub unsafe fn startup() {
    #[cfg(windows)]
    keep_handles();
    // SAFETY: the caller's.
    let found = unsafe { adopt_old_env() };
    if let Some(n) = found.notice() {
        eprintln!("{BIN}: {n}");
    }
    // SAFETY: the caller's. After the old names, so either spelling of a setting that is gone is found.
    unsafe { crate::settings::adopt_removed() };
    crate::settings::say_unreadable();
    // A state directory named outright is used as it is.
    if crate::settings::CONFIG_DIR.given().is_some() {
        return;
    }
    match migrate_state_dir(&home()) {
        Migrated::Nothing => {}
        Migrated::Moved => eprintln!(
            "{BIN}: moved ~/{OLD_STATE_DIR} to ~/{STATE_DIR} (~/{OLD_STATE_DIR} links to it)"
        ),
        Migrated::MovedNoLink(e) => {
            eprintln!("{BIN}: moved ~/{OLD_STATE_DIR} to ~/{STATE_DIR}, but {e}")
        }
        Migrated::Failed(e) => eprintln!("{BIN}: couldn't {e}: using ~/{OLD_STATE_DIR}"),
    }
}

/// The state directory to use: `~/.ampup-memory`, or `~/.memstore` where moving it failed (it is still there).
pub fn current_state_dir() -> PathBuf {
    let new = state_dir();
    let old = home().join(OLD_STATE_DIR);
    if std::fs::symlink_metadata(&new).is_err() && std::fs::metadata(&old).is_ok_and(|m| m.is_dir())
    {
        return old;
    }
    new
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_map_both_ways() {
        assert_eq!(env_name("MEMSTORE_URL"), "AMPUP_MEMORY_URL");
        assert_eq!(env_name("AMPUP_MEMORY_URL"), "AMPUP_MEMORY_URL");
        assert_eq!(env_name("MEMSTORE_"), "MEMSTORE_");
        assert_eq!(env_name("HOME"), "HOME");
        assert_eq!(old_env_name("AMPUP_MEMORY_FLAG_X"), "MEMSTORE_FLAG_X");
        assert_eq!(old_env_name("OPENAI_API_KEY"), "OPENAI_API_KEY");
    }

    #[test]
    fn state_dir_moves_once_and_links() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(OLD_STATE_DIR);
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("config.json"), "{}").unwrap();
        assert_eq!(migrate_state_dir(home.path()), Migrated::Moved);
        let new = home.path().join(STATE_DIR);
        assert_eq!(
            std::fs::read_to_string(new.join("config.json")).unwrap(),
            "{}"
        );
        assert!(
            std::fs::symlink_metadata(&old)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(old.join("config.json")).unwrap(),
            "{}"
        );
        // Again: nothing to do.
        assert_eq!(migrate_state_dir(home.path()), Migrated::Nothing);
    }

    #[test]
    fn concurrent_first_runs_lose_nothing() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(OLD_STATE_DIR);
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("credentials.json"), "secret").unwrap();
        let runs: Vec<_> = (0..8)
            .map(|_| {
                let h = home.path().to_path_buf();
                std::thread::spawn(move || migrate_state_dir(&h))
            })
            .collect();
        let done: Vec<_> = runs.into_iter().map(|r| r.join().unwrap()).collect();
        assert!(
            done.iter()
                .all(|d| matches!(d, Migrated::Moved | Migrated::Nothing)),
            "{done:?}"
        );
        assert_eq!(
            done.iter().filter(|d| **d == Migrated::Moved).count(),
            1,
            "{done:?}"
        );
        let new = home.path().join(STATE_DIR);
        assert_eq!(
            std::fs::read_to_string(new.join("credentials.json")).unwrap(),
            "secret"
        );
        assert_eq!(
            std::fs::read_to_string(old.join("credentials.json")).unwrap(),
            "secret"
        );
    }

    #[test]
    fn a_new_dir_is_left_alone() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(OLD_STATE_DIR)).unwrap();
        std::fs::create_dir(home.path().join(STATE_DIR)).unwrap();
        assert_eq!(migrate_state_dir(home.path()), Migrated::Nothing);
        assert!(home.path().join(OLD_STATE_DIR).is_dir());
    }

    #[test]
    fn notice_names_what_it_read() {
        let f = OldEnv {
            adopted: vec!["MEMSTORE_URL".into()],
            ignored: vec!["MEMSTORE_ORG".into()],
        };
        let n = f.notice().unwrap();
        assert!(n.contains("read MEMSTORE_URL as AMPUP_MEMORY_URL"), "{n}");
        assert!(
            n.contains("ignored MEMSTORE_ORG: AMPUP_MEMORY_ORG set too"),
            "{n}"
        );
        assert_eq!(OldEnv::default().notice(), None);
    }
}
