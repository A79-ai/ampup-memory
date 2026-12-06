//! `backup` and `restore`.
//!
//! The engine's local store is a set of Iceberg tables under the data directory plus `catalog.json`; the
//! engine's self-hosting guide says to take a backup with the servers stopped, since commits land in the tables
//! first and the ledger last. So a backup stops the engine this program can stop (never the engine's own launchd
//! or systemd service, nor an engine command at work), archives the directory while holding both the engine's
//! lock and the start lock (so no session's autostart opens it meanwhile), and starts the engine again on every
//! path, even when archiving failed.
//!
//! A backup restores into any fresh or empty directory: the directory it was taken from by default, or another
//! (the engine opens a moved or copied store's own data). Restore holds the start lock while it unpacks, so the front's keeper doesn't start an engine on a
//! half-restored directory.
//!
//! A backup is encrypted with age (X25519) to a key file the person keeps outside the data directory
//! (`~/.ampup-memory-backup-key.txt` by default, made on the first backup), since the archive holds every key in the
//! directory. `--no-encrypt` writes a plain `.tar.gz`, as backups were before; restore reads both. Restore reads the
//! archive itself (no `tar` command) and checks every member before writing any: no absolute path, no `..`, no link
//! that could point outside the directory, no device or pipe, and exactly one manifest it understands.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use age::secrecy::ExposeSecret;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::engine;
use crate::files;

/// Archive members left out: the log, the locks, and the embedding cache (recomputed on this machine).
const EXCLUDE: &[&str] = &[
    "./logs",
    "./.lock",
    "./autostart.lock",
    "./front.lock",
    "./embeddings",
    "./catalog.json.tmp",
    "./personal.json.tmp",
    "./personal-server.json.tmp",
];
/// What the archive says about itself, at its top.
const MANIFEST: &str = "ampup-memory-backup.json";
const PREFIX: &str = "ampup-memory-";
const SUFFIX: &str = ".tar.gz";
/// An encrypted backup's name ends so.
const AGE_SUFFIX: &str = ".tar.gz.age";
/// The first bytes of an age file (binary format).
const AGE_MAGIC: &[u8] = b"age-encryption.org/v1\n";
/// The backup key's default name, in the home directory (outside the data directory and the backups).
const KEY_FILE: &str = ".ampup-memory-backup-key.txt";
/// The manifest is a few lines of JSON; anything bigger isn't ours.
const MAX_MANIFEST: u64 = 64 * 1024;

pub fn default_backups() -> Result<PathBuf> {
    Ok(files::home()?.join(".ampup-memory-backups"))
}

pub fn default_key() -> Result<PathBuf> {
    Ok(files::home()?.join(KEY_FILE))
}

pub struct BackupArgs {
    pub dir: Option<PathBuf>,
    pub to: Option<PathBuf>,
    pub keep: usize,
    /// The age key file [default: ~/.ampup-memory-backup-key.txt]; made where it doesn't exist.
    pub key: Option<PathBuf>,
    /// Write a plain .tar.gz instead.
    pub no_encrypt: bool,
}

pub fn backup(a: BackupArgs) -> Result<()> {
    let dir = files::resolve_dir(a.dir.as_deref())?;
    if !dir.join("catalog.json").exists() && !dir.join("warehouse").exists() {
        bail!(
            "{} holds no AmpUp Memory store: nothing to back up",
            dir.display()
        );
    }
    // Where: a file named by --to, else a directory (--to, or the default) keeping the last `keep`.
    let to = a.to.clone().unwrap_or(default_backups()?);
    let to_file = to
        .to_str()
        .is_some_and(|s| s.ends_with(SUFFIX) || s.ends_with(".tgz") || s.ends_with(".age"));
    let encrypt = !a.no_encrypt;
    if to_file {
        let named_age = to.to_str().is_some_and(|s| s.ends_with(".age"));
        if encrypt && !named_age {
            bail!(
                "{} names a plain archive, but backups are encrypted: give a name ending in {AGE_SUFFIX}, or \
                 pass --no-encrypt for a plain .tar.gz",
                to.display()
            );
        }
        if !encrypt && named_age {
            bail!(
                "{} names an encrypted archive, but --no-encrypt writes a plain one: give a name ending in {SUFFIX}",
                to.display()
            );
        }
    }
    let (out_dir, target) = if to_file {
        let parent = to
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        if to.exists() {
            bail!("{} exists already: name a new file", to.display());
        }
        (parent, to.clone())
    } else {
        let suffix = if encrypt { AGE_SUFFIX } else { SUFFIX };
        (to.clone(), to.join(stamped_name(&to, suffix)))
    };
    // The key first: a missing or unusable one stops nothing.
    let recipient = if encrypt {
        let key = match &a.key {
            Some(k) => files::canonical(k)?,
            None => files::canonical(&default_key()?)?,
        };
        Some(backup_recipient(&key, &dir, &files::canonical(&out_dir)?)?)
    } else {
        None
    };
    files::create_private_dir(&out_dir)?;

    // Hold off autostarts, then stop what serves the directory (refusing what can't be stopped here).
    let start_lock = engine::take_start_lock(&dir, engine::START_WAIT)?;
    let was = engine::stoppable(&dir)?;
    let personal_port = files::read_personal(&dir)
        .as_ref()
        .and_then(files::personal_port);
    let restart_port = was.as_ref().and_then(|s| s.port).or(personal_port);
    if was.is_some() && restart_port.is_none() {
        bail!("couldn't tell which port the engine serves, to start it again: nothing was changed");
    }
    let engine_lock = match &was {
        Some(s) => {
            println!(
                "stopping the engine (pid {}) for a consistent backup…",
                s.pid
            );
            engine::stop(&dir, s, engine::STOP_WITHIN)?
        }
        // Nobody serves it: hold its lock anyway so nothing opens it while it is archived.
        None => match engine::try_take(&dir.join(files::ENGINE_LOCK))? {
            Some(f) => f,
            None => bail!("{} came into use meanwhile: try again", dir.display()),
        },
    };

    let archived = archive(&dir, &out_dir, &target, recipient.as_ref());
    drop(engine_lock);

    // Start it again whatever came of the archive.
    let restarted = match (&was, restart_port) {
        (Some(_), Some(port)) => {
            let keyed = was
                .as_ref()
                .and_then(|s| s.keyed_port)
                .unwrap_or_else(|| crate::front::keyed_port(&dir, port));
            Some(engine::start(&dir, port, keyed).map(|pid| (pid, port)))
        }
        _ => None,
    };
    drop(start_lock);

    let bytes = match archived {
        Ok(b) => b,
        Err(e) => {
            let engine = match &restarted {
                Some(Ok((pid, port))) => {
                    format!("the engine is serving again on port {port} (pid {pid})")
                }
                Some(Err(r)) => format!(
                    "the engine didn't start again ({r:#}): run `ampup-memory personal init`"
                ),
                None => "the engine wasn't running, so it wasn't started".into(),
            };
            return Err(e.context(format!("the backup failed, nothing was written; {engine}")));
        }
    };
    files::record_backup(&dir, &target, bytes)?;
    if encrypt {
        println!(
            "backed up {} to {} ({}, encrypted with your backup key; readable by you alone)",
            dir.display(),
            target.display(),
            files::human_bytes(bytes)
        );
    } else {
        println!(
            "backed up {} to {} ({}, NOT encrypted (--no-encrypt): it holds llm.json, the sealing key and the CA's \
             key; readable by you alone)",
            dir.display(),
            target.display(),
            files::human_bytes(bytes)
        );
    }
    match restarted {
        Some(Ok((pid, port))) => {
            println!("engine serving again on http://127.0.0.1:{port} (pid {pid})")
        }
        Some(Err(e)) => {
            return Err(e.context(
                "the backup is complete, but the engine didn't start again: run `ampup-memory personal init`",
            ));
        }
        None => println!("the engine wasn't running, so it wasn't started"),
    }
    if !to_file {
        prune(&out_dir, a.keep)?;
    }
    Ok(())
}

fn stamped_name(dir: &Path, suffix: &str) -> String {
    let stamp: String = files::now_rfc3339()
        .chars()
        .filter(|c| *c != '-' && *c != ':')
        .collect();
    let mut name = format!("{PREFIX}{stamp}{suffix}");
    let mut n = 2;
    while dir.join(&name).exists() {
        name = format!("{PREFIX}{stamp}-{n}{suffix}");
        n += 1;
    }
    name
}

/// True where `p` is `dir` or inside it (both canonical).
fn inside(p: &Path, dir: &Path) -> bool {
    p.starts_with(dir)
}

/// The recipient backups are encrypted to, from the key file at `key` (canonical), made there where it doesn't
/// exist yet. The key may not live in the data directory (it would be in the backup it opens) nor where the backups
/// go (whoever has them would have it too).
fn backup_recipient(key: &Path, dir: &Path, out_dir: &Path) -> Result<age::x25519::Recipient> {
    if inside(key, dir) {
        bail!(
            "the backup key {} is inside the data directory {}, so every backup would carry the key that opens \
             it: keep it elsewhere (--key FILE)",
            key.display(),
            dir.display()
        );
    }
    if inside(key, out_dir) {
        bail!(
            "the backup key {} is in the backup directory {}, next to the backups it opens: keep it elsewhere \
             (--key FILE)",
            key.display(),
            out_dir.display()
        );
    }
    if key.exists() {
        return Ok(read_identity(key)?.to_public());
    }
    if !key.parent().is_some_and(Path::is_dir) {
        bail!("{}: its directory doesn't exist", key.display());
    }
    let id = age::x25519::Identity::generate();
    let public = id.to_public();
    let text = format!(
        "# AmpUp Memory backup key (age). Backups made with it can't be restored without it.\n\
         # created: {}\n# public key: {public}\n{}\n",
        files::now_rfc3339(),
        id.to_string().expose_secret()
    );
    files::write_private_new(key)?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(key)
        .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|_| f.sync_all()))
        .with_context(|| format!("{}", key.display()))?;
    println!(
        "made a backup key: {}\n  Backups are encrypted with it, and can't be restored without it. Keep a copy \
         somewhere other than this Mac (a password manager, a USB stick): a key that lives only here is lost with \
         it. It is a standard age key: `age -d -i <key> <backup>` opens a backup too.",
        key.display()
    );
    Ok(public)
}

/// The age identity in the key file at `key`: its one `AGE-SECRET-KEY-1...` line. The file must be its owner's alone.
fn read_identity(key: &Path) -> Result<age::x25519::Identity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(key)
            .with_context(|| format!("{}", key.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            bail!(
                "the backup key {} can be read by others (mode {:o}): `chmod 600 {}` first",
                key.display(),
                mode & 0o777,
                key.display()
            );
        }
    }
    let text = std::fs::read_to_string(key).with_context(|| format!("{}", key.display()))?;
    let mut keys = text
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("AGE-SECRET-KEY-1"));
    match (keys.next(), keys.next()) {
        (Some(k), None) => k
            .parse::<age::x25519::Identity>()
            .map_err(|e| anyhow!("{}: not an age key ({e})", key.display())),
        (None, _) => bail!("{} holds no age key (AGE-SECRET-KEY-1...)", key.display()),
        (Some(_), Some(_)) => bail!("{} holds more than one age key", key.display()),
    }
}

/// Archives `dir` (all but [`EXCLUDE`], plus the manifest) to `target`, through a temporary file, readable by its
/// owner alone; encrypted to `recipient` where one is given, tar's output streamed through age so no plain archive
/// is ever written. Returns its size.
fn archive(
    dir: &Path,
    out_dir: &Path,
    target: &Path,
    recipient: Option<&age::x25519::Recipient>,
) -> Result<u64> {
    let staging = out_dir.join(format!(".staging-{}", std::process::id()));
    std::fs::create_dir_all(&staging).with_context(|| format!("create {}", staging.display()))?;
    let tmp = out_dir.join(format!(".partial-{}{SUFFIX}", std::process::id()));
    let result = (|| -> Result<u64> {
        let manifest = json!({
            "version": 1,
            "source_dir": dir.display().to_string(),
            "created": files::now_rfc3339(),
            "made_by": format!("ampup-memory personal backup {}", env!("CARGO_PKG_VERSION")),
            "encrypted": recipient.is_some(),
        });
        std::fs::write(
            staging.join(MANIFEST),
            serde_json::to_string_pretty(&manifest)?,
        )?;
        // The archive holds every key in the directory (the model's, the sealing key, the CA's and the ACME
        // account's): made 0600 before a byte goes into it, never chmodded afterwards.
        let _ = std::fs::remove_file(&tmp);
        files::write_private_new(&tmp)?;
        let mut cmd = Command::new("tar");
        // macOS's tar would add an AppleDouble `._name` member for each file's extended attributes.
        cmd.env("COPYFILE_DISABLE", "1");
        cmd.arg("-czf");
        match recipient {
            Some(_) => cmd.arg("-"),
            None => cmd.arg(&tmp),
        };
        cmd.arg("-C").arg(dir);
        for e in EXCLUDE {
            cmd.args(["--exclude", e]);
        }
        cmd.arg(".").arg("-C").arg(&staging).arg(MANIFEST);
        match recipient {
            None => {
                let out = cmd
                    .stdin(Stdio::null())
                    .output()
                    .context("couldn't run tar")?;
                if !out.status.success() {
                    bail!(
                        "tar failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
            }
            Some(r) => encrypt_from(cmd, &tmp, r)?,
        }
        files::set_mode(&tmp, 0o600)?;
        std::fs::rename(&tmp, target).with_context(|| format!("{}", target.display()))?;
        Ok(std::fs::metadata(target)?.len())
    })();
    let _ = std::fs::remove_dir_all(&staging);
    let _ = std::fs::remove_file(&tmp);
    result
}

/// Runs `tar` (writing to its stdout) and encrypts what it writes into `tmp` (already made, 0600).
fn encrypt_from(mut tar: Command, tmp: &Path, r: &age::x25519::Recipient) -> Result<()> {
    let mut child = tar
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("couldn't run tar")?;
    let mut stderr = child.stderr.take().expect("piped");
    let errs = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let mut stdout = child.stdout.take().expect("piped");
    let written = (|| -> Result<()> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(tmp)
            .with_context(|| format!("{}", tmp.display()))?;
        let enc = age::Encryptor::with_recipients(std::iter::once(r as &dyn age::Recipient))
            .map_err(|e| anyhow!("age: {e}"))?;
        let mut w = enc.wrap_output(std::io::BufWriter::new(file))?;
        std::io::copy(&mut stdout, &mut w).context("encrypting the archive")?;
        let file = w
            .finish()?
            .into_inner()
            .map_err(|e| anyhow!("writing {}: {}", tmp.display(), e.error()))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(stdout);
    let status = child.wait().context("tar")?;
    let errs = errs.join().unwrap_or_default();
    // A failed write stops tar too (its pipe closes): say what failed first.
    written?;
    if !status.success() {
        bail!("tar failed: {}", errs.trim());
    }
    Ok(())
}

/// Keeps the newest `keep` archives this program named in `dir`; nothing else there is touched.
fn prune(dir: &Path, keep: usize) -> Result<()> {
    let mut ours: Vec<PathBuf> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with(PREFIX) && (n.ends_with(SUFFIX) || n.ends_with(AGE_SUFFIX))
            })
        })
        .collect();
    ours.sort();
    let drop_n = ours.len().saturating_sub(keep.max(1));
    for p in &ours[..drop_n] {
        std::fs::remove_file(p).with_context(|| format!("remove {}", p.display()))?;
        println!("removed an older backup: {}", p.display());
    }
    Ok(())
}

pub struct RestoreArgs {
    pub archive: PathBuf,
    pub dir: Option<PathBuf>,
    /// The age key file an encrypted backup was made with [default: ~/.ampup-memory-backup-key.txt].
    pub key: Option<PathBuf>,
}

/// A backup's plaintext: the tar.gz, decrypted first where it is an age file.
/// What [`open_archive`] reads: tar over gzip over the file (or its decryption).
type Plain = tar::Archive<flate2::read::GzDecoder<Box<dyn Read>>>;

fn open_archive(archive: &Path, id: Option<&age::x25519::Identity>) -> Result<Plain> {
    let mut f = BufReader::new(
        std::fs::File::open(archive).with_context(|| format!("{}", archive.display()))?,
    );
    let gz: Box<dyn Read> = match id {
        Some(id) => {
            let d = age::Decryptor::new_buffered(f)
                .map_err(|e| anyhow!("{}: {e}", archive.display()))?;
            Box::new(
                d.decrypt(std::iter::once(id as &dyn age::Identity))
                    .map_err(|e| {
                        anyhow!(
                            "{} can't be decrypted with this key ({e}): name the key it was made with (--key FILE)",
                            archive.display()
                        )
                    })?,
            )
        }
        None => {
            let _ = f.fill_buf()?;
            Box::new(f)
        }
    };
    let mut a = tar::Archive::new(flate2::read::GzDecoder::new(gz));
    a.set_preserve_permissions(false);
    a.set_mask(0o022);
    a.set_preserve_ownerships(false);
    a.set_unpack_xattrs(false);
    a.set_overwrite(false);
    a.set_preserve_mtime(true);
    Ok(a)
}

/// What kind of file `archive` is: Some(true) an age file, Some(false) a gzip file, None neither.
fn sniff(archive: &Path) -> Result<Option<bool>> {
    let mut head = [0u8; 22];
    let mut f = std::fs::File::open(archive).with_context(|| format!("{}", archive.display()))?;
    let mut n = 0;
    while n < head.len() {
        match f.read(&mut head[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(if head[..n].starts_with(AGE_MAGIC) {
        Some(true)
    } else if head[..n].starts_with(&[0x1f, 0x8b]) {
        Some(false)
    } else {
        None
    })
}

/// A member's path inside the directory, `./` dropped: None for the directory itself; an error for an absolute path
/// or one with `..`.
fn member_path(p: &Path) -> std::result::Result<Option<PathBuf>, &'static str> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            Component::ParentDir => return Err("goes up with '..'"),
            Component::RootDir | Component::Prefix(_) => return Err("is an absolute path"),
        }
    }
    Ok((!out.as_os_str().is_empty()).then_some(out))
}

/// A link's target may only point down from where the link is: relative, without `..`. (Lexically "staying inside"
/// isn't enough once links chain through each other.)
fn link_ok(target: &Path) -> bool {
    !target.as_os_str().is_empty()
        && target
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Reads every member's header before anything is written: each stays inside the directory and is a file,
/// directory or a link pointing down; exactly one manifest, at the top, that this program wrote; a catalog.json.
/// Reads to the end, so a truncated or altered archive (the age stream, gzip's checksum) is refused here.
fn check_archive(archive: &Path, id: Option<&age::x25519::Identity>) -> Result<Value> {
    let refuse = |m: &Path, why: &str| {
        anyhow!(
            "{} has a member that {why} ({}): refused, nothing was written",
            archive.display(),
            files_display(m)
        )
    };
    let mut a = open_archive(archive, id)?;
    let mut manifests = Vec::new();
    let mut catalog = false;
    for e in a
        .entries()
        .with_context(|| format!("{} isn't a readable archive", archive.display()))?
    {
        let mut e = e.with_context(|| format!("{} isn't a readable archive", archive.display()))?;
        let raw = e.path()?.into_owned();
        let path = member_path(&raw).map_err(|why| refuse(&raw, why))?;
        let kind = e.header().entry_type();
        use tar::EntryType as K;
        match kind {
            K::Regular | K::Continuous | K::Directory => {}
            K::XGlobalHeader | K::XHeader | K::GNULongName | K::GNULongLink => continue,
            K::Symlink | K::Link => {
                let target = e
                    .link_name()?
                    .ok_or_else(|| refuse(&raw, "is a link to nothing"))?;
                if !link_ok(&target) {
                    return Err(refuse(
                        &raw,
                        &format!(
                            "is a link that could point outside the directory (to {})",
                            files_display(&target)
                        ),
                    ));
                }
            }
            _ => return Err(refuse(&raw, "isn't a file, a directory or a link")),
        }
        let Some(path) = path else {
            if kind != K::Directory {
                return Err(refuse(&raw, "is the directory itself, but not a directory"));
            }
            continue;
        };
        if path == Path::new(MANIFEST) {
            if kind != K::Regular || e.size() > MAX_MANIFEST {
                return Err(refuse(&raw, "isn't a manifest this program wrote"));
            }
            let mut body = Vec::new();
            (&mut e).take(MAX_MANIFEST).read_to_end(&mut body)?;
            manifests.push(body);
        } else if path == Path::new("catalog.json") && kind == K::Regular {
            catalog = true;
        }
    }
    // The rest of the stream: gzip's CRC, then whatever follows it (tar pads a pipe's output to whole blocks), so an
    // age file is authenticated to its end.
    let damaged = || format!("{} is damaged or was altered", archive.display());
    let mut gz = a.into_inner();
    std::io::copy(&mut gz, &mut std::io::sink()).with_context(damaged)?;
    std::io::copy(&mut gz.into_inner(), &mut std::io::sink()).with_context(damaged)?;
    let body = match manifests.as_slice() {
        [b] => b,
        [] => bail!(
            "{} isn't an AmpUp Memory backup from `ampup-memory personal backup` (no {MANIFEST})",
            archive.display()
        ),
        _ => bail!(
            "{} holds more than one {MANIFEST}: refused",
            archive.display()
        ),
    };
    if !catalog {
        bail!(
            "{} isn't an AmpUp Memory backup from `ampup-memory personal backup` (no catalog.json)",
            archive.display()
        );
    }
    let manifest: Value = serde_json::from_slice(body)
        .with_context(|| format!("{MANIFEST} in {} isn't JSON", archive.display()))?;
    if manifest.get("version").and_then(Value::as_u64) != Some(1) {
        bail!(
            "{MANIFEST} in {} is of a version this program doesn't know ({}): a newer ampup-memory \
             restores it",
            archive.display(),
            manifest.get("version").unwrap_or(&Value::Null)
        );
    }
    match manifest.get("source_dir").and_then(Value::as_str) {
        Some(d)
            if Path::new(d).is_absolute()
                && !Path::new(d).components().any(|c| c == Component::ParentDir) => {}
        _ => bail!(
            "{MANIFEST} in {} names no absolute source_dir",
            archive.display()
        ),
    }
    Ok(manifest)
}

/// An AppleDouble member (`._name`): the extended attributes macOS's tar stored beside a file in backups made
/// before it was told not to. macOS's tar folds them back into attributes; here they are skipped, never written as
/// files into the store.
fn is_apple_double(p: &Path) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("._"))
}

/// A path from an archive, for a message: control characters shown as '?'.
fn files_display(p: &Path) -> String {
    p.to_string_lossy()
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .take(200)
        .collect()
}

/// Writes every member but the manifest into `dir` (empty), checked by [`check_archive`] already.
fn extract(archive: &Path, id: Option<&age::x25519::Identity>, dir: &Path) -> Result<()> {
    let mut a = open_archive(archive, id)?;
    for e in a.entries()? {
        let mut e = e?;
        let raw = e.path()?.into_owned();
        let Ok(Some(path)) = member_path(&raw) else {
            continue;
        };
        if path == Path::new(MANIFEST)
            || is_apple_double(&path)
            || matches!(
                e.header().entry_type(),
                tar::EntryType::XGlobalHeader | tar::EntryType::XHeader
            )
        {
            continue;
        }
        if !e
            .unpack_in(dir)
            .with_context(|| format!("restoring {}", files_display(&raw)))?
        {
            bail!(
                "{} would land outside {}",
                files_display(&raw),
                dir.display()
            );
        }
    }
    Ok(())
}

pub fn restore(a: RestoreArgs) -> Result<()> {
    let archive = files::canonical(&a.archive)?;
    if !archive.is_file() {
        bail!("{} isn't a file", archive.display());
    }
    let identity = match sniff(&archive)? {
        Some(true) => {
            let key = match &a.key {
                Some(k) => files::canonical(k)?,
                None => files::canonical(&default_key()?)?,
            };
            if !key.exists() {
                bail!(
                    "{} is encrypted: restoring it needs the backup key it was made with, and {} doesn't exist. \
                     Name it with --key FILE (the copy you kept of ~/{KEY_FILE})",
                    archive.display(),
                    key.display()
                );
            }
            Some(read_identity(&key)?)
        }
        Some(false) => None,
        None => bail!(
            "{} isn't a backup made by `backup` (neither an encrypted .tar.gz.age nor a .tar.gz)",
            archive.display()
        ),
    };
    let manifest = check_archive(&archive, identity.as_ref())?;
    let source = manifest
        .get("source_dir")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("{MANIFEST} names no source_dir"))?;

    let dir = match &a.dir {
        Some(d) => files::resolve_dir(Some(d))?,
        None => source.clone(),
    };
    let fresh = match std::fs::read_dir(&dir) {
        Ok(mut rd) => rd.next().is_none(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(anyhow::Error::from(e).context(format!("{}", dir.display()))),
    };
    if !fresh {
        bail!(
            "{} isn't empty: restore goes into a fresh or empty directory, so nothing is overwritten. Move it \
             aside first (stop its engine: `ampup-memory personal status` says whether one runs), or restore \
             elsewhere with --dir",
            dir.display()
        );
    }
    let made = files::create_private_dir(&dir)?;
    // No engine starts on it (the front's keeper, a session's autostart) until it is all there. The lock file is
    // the only thing in it until then, and stays out of backups.
    let start_lock = engine::take_start_lock(&dir, engine::START_WAIT)?;
    if let Err(e) = extract(&archive, identity.as_ref(), &dir) {
        // Leave nothing half-restored.
        if made {
            let _ = std::fs::remove_dir_all(&dir);
        } else if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                let _ = if p.is_dir() && !p.is_symlink() {
                    std::fs::remove_dir_all(&p)
                } else {
                    std::fs::remove_file(&p)
                };
            }
        }
        return Err(e.context("restoring failed, nothing was kept"));
    }
    files::set_mode(&dir, 0o700)?;
    drop(start_lock);
    println!(
        "restored {} into {} (taken {}{})",
        archive.display(),
        dir.display(),
        manifest
            .get("created")
            .and_then(|v| v.as_str())
            .unwrap_or("?"),
        if identity.is_some() {
            ", decrypted"
        } else {
            ""
        }
    );
    let default = files::default_dir()
        .ok()
        .and_then(|d| files::canonical(&d).ok());
    let dir_flag = if default.as_deref() == Some(dir.as_path()) {
        String::new()
    } else {
        format!(" --dir {}", dir.display())
    };
    // The backup's ports come with it: where the original (or anything) still holds them, this one needs others.
    let port = files::read_personal(&dir)
        .as_ref()
        .and_then(files::personal_port)
        .unwrap_or(files::DEFAULT_PORT);
    let keyed = crate::front::keyed_port(&dir, port);
    let held: Vec<u16> = [port, keyed]
        .into_iter()
        .filter(|p| engine::probe(*p) != engine::Answer::Free)
        .collect();
    if held.is_empty() {
        println!("start it: ampup-memory personal init{dir_flag}");
    } else {
        println!(
            "start it: ampup-memory personal init{dir_flag} --port <port> --keyed-port <port>\n  (the backup serves on \
             port {port}, keyed port {keyed}; {} in use{}, so give it others)",
            held.iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(" and "),
            if dir != source {
                format!(", perhaps by the original in {}", source.display())
            } else {
                String::new()
            }
        );
    }
    Ok(())
}
