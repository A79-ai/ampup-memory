//! Files put in place whole: written under a name of their own in a folder beside, then renamed, so a reader finds a
//! file as it was or as it is now. The name beside goes with its write, whether that worked or not. What a process
//! that stopped halfway left there is removed by the next to look: at once in a folder only one process writes to
//! ([`clear_all`]), and in one that several may share, once it is [`LEFT_FOR`] old ([`Folder::clear`]).

use std::collections::HashSet;
use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};

/// The files being written by this process now.
static WRITING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// Puts `bytes` at `to` in one step: written under a name of its own in `writing`, on the same disk, and renamed.
/// `before` is asked right before the rename: its error stops it. `synced`: on the disk before that, for a file that
/// is never written again.
pub(crate) fn replace(
    writing: &Path,
    to: &Path,
    bytes: &[u8],
    synced: bool,
    before: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(writing)?;
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = writing.join(uuid::Uuid::new_v4().to_string());
    WRITING.lock().unwrap().insert(part.clone());
    let done = std::fs::File::create_new(&part)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            if synced { f.sync_all() } else { Ok(()) }
        })
        .and_then(|()| before())
        .and_then(|()| std::fs::rename(&part, to));
    if done.is_err() {
        // What can't be deleted now goes when the folder is next cleared.
        let _ = std::fs::remove_file(&part);
    }
    WRITING.lock().unwrap().remove(&part);
    done
}

/// [`replace`], for a file that may be written again.
pub fn put(writing: &Path, to: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace(writing, to, bytes, false, || Ok(()))
}

/// The files in `writing` that no write under way here is of.
fn left(writing: &Path) -> std::io::Result<Vec<PathBuf>> {
    let files = match std::fs::read_dir(writing) {
        Err(e) if e.kind() == NotFound => return Ok(vec![]),
        files => files?,
    };
    let mut out = vec![];
    for file in files {
        let path = file?.path();
        if !WRITING.lock().unwrap().contains(&path) {
            out.push(path);
        }
    }
    Ok(out)
}

fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Deletes the files in `writing` that no write under way here is of, where one process alone writes to it.
pub fn clear_all(writing: &Path) -> std::io::Result<()> {
    left(writing)?.iter().try_for_each(|f| remove(f))
}

/// How old a file beside must be to count as left behind where another process may be writing it. A write takes
/// seconds; one still going then fails at its rename and leaves nothing.
const LEFT_FOR: Duration = Duration::from_secs(10 * 60);

fn left_for() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(s) = crate::settings::test("left_for_secs") {
        return Duration::from_secs(s.parse().unwrap());
    }
    LEFT_FOR
}

/// Whether a file beside is named as this engine names one, or as an older one did (the file's own name, a dot and 8
/// letters or digits): any other isn't its to delete.
fn is_ours(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    uuid::Uuid::parse_str(name).is_ok()
        || name
            .rsplit_once('.')
            .is_some_and(|(_, r)| r.len() == 8 && r.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Deletes the files left in `writing` that are old enough: how long until the next one is, where one isn't yet. One
/// that can't be deleted keeps none of the others.
fn clear_old(writing: &Path) -> std::io::Result<Option<Duration>> {
    let old = left_for();
    let mut next: Option<Duration> = None;
    let mut done = Ok(());
    for path in left(writing)?.into_iter().filter(|p| is_ours(p)) {
        let meta = match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == NotFound => continue,
            meta => meta?,
        };
        if !meta.is_file() {
            continue;
        }
        let age = meta.modified()?.elapsed().unwrap_or_default();
        if age >= old {
            done = done.and(remove(&path));
        } else {
            let wait = old - age;
            next = Some(next.map_or(wait, |n| n.min(wait)));
        }
    }
    done.map(|()| next)
}

/// The folders to be cleared again once a file in them is old enough.
static WAITING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// Clears `writing` of what is old enough, and has it cleared again where something is left.
pub(crate) fn clear_later(writing: PathBuf) {
    match clear_old(&writing) {
        Ok(None) => {}
        Ok(Some(wait)) => clear_after(writing, wait),
        Err(e) => {
            eprintln!(
                "{}: can't be cleared ({e}); trying again",
                writing.display()
            );
            clear_after(writing, LEFT_FOR);
        }
    }
}

/// Clears `writing` again after `wait`, and until nothing is left there: once however many ask.
fn clear_after(writing: PathBuf, mut wait: Duration) {
    // A command with no runtime ends before: the next process to open the folder clears it.
    let Ok(on) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if !WAITING.lock().unwrap().insert(writing.clone()) {
        return;
    }
    on.spawn(async move {
        loop {
            tokio::time::sleep(wait).await;
            // Held while it looks: one that finds a newer file meanwhile finds this ended, and asks again.
            let mut waiting = WAITING.lock().unwrap();
            wait = match clear_old(&writing) {
                Ok(None) => {
                    waiting.remove(&writing);
                    return;
                }
                Ok(Some(next)) => next,
                Err(e) => {
                    eprintln!(
                        "{}: can't be cleared ({e}); trying again",
                        writing.display()
                    );
                    LEFT_FOR
                }
            };
        }
    });
}

/// A folder of files each written once and read by path: a directory, or a place in a bucket.
pub struct Folder {
    /// What reads, lists and deletes in it. A file is written by [`Folder::put`].
    pub op: opendal::Operator,
    /// The directory, where it is one.
    dir: Option<PathBuf>,
}

/// Stops a write its caller no longer waits for, before its file is in place.
struct GivenUp(Arc<AtomicBool>);

impl Drop for GivenUp {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Folder {
    /// The folder at `location` ([`crate::search::embed_cache::operator`]), cleared of what was left in it.
    pub fn open(location: &str) -> Result<Folder> {
        let (op, dir) = crate::search::embed_cache::operator(location)?;
        if let Some(writing) = dir.as_deref().map(beside) {
            clear_later(writing);
        }
        Ok(Folder { op, dir })
    }

    /// Puts `bytes` at `path`; without `again`, only where nothing is there yet.
    pub async fn put(&self, path: &str, bytes: Vec<u8>, again: bool) -> Result<()> {
        let Some(dir) = &self.dir else {
            let w = self.op.write_with(path, bytes);
            let once = !again && self.op.info().full_capability().write_with_if_not_exists;
            return match w.if_not_exists(once).await {
                Err(e) if e.kind() != opendal::ErrorKind::ConditionNotMatch => {
                    Err(e).context(format!("write {path}"))
                }
                _ => Ok(()),
            };
        };
        let (to, writing) = (dir.join(path), beside(dir));
        let given_up = Arc::new(AtomicBool::new(false));
        let _waits = GivenUp(given_up.clone());
        tokio::task::spawn_blocking(move || {
            if !again && to.try_exists()? {
                return Ok(());
            }
            replace(&writing, &to, &bytes, true, || {
                match given_up.load(Ordering::SeqCst) {
                    true => Err(std::io::Error::other("given up")),
                    false => Ok(()),
                }
            })
        })
        .await?
        .with_context(|| format!("write {path}"))
    }

    /// Deletes the file at `path`, if it is there.
    pub async fn remove(&self, path: &str) -> Result<()> {
        match self.op.delete(path).await {
            Err(e) if e.kind() != opendal::ErrorKind::NotFound => {
                Err(e).context(format!("delete {path}"))
            }
            _ => Ok(()),
        }
    }

    /// Deletes everything under `path`. Where another delete of the same takes a part first, it goes over the rest.
    pub async fn remove_dir(&self, path: &str) -> Result<()> {
        for tried in 1.. {
            match self.op.delete_with(path).recursive(true).await {
                Err(e) if e.kind() == opendal::ErrorKind::NotFound && tried < 10 => {}
                done => return done.with_context(|| format!("delete {path}")),
            }
        }
        unreachable!("it ends at the tenth try")
    }

    /// Deletes what writes that never finished left here, whatever they were of: now, or once it is old enough, where
    /// it may still be another process's.
    pub async fn clear(&self) {
        if let Some(writing) = self.dir.as_deref().map(beside) {
            let _ = tokio::task::spawn_blocking(move || clear_later(writing)).await;
        }
    }
}

/// Where a folder's files are written before they are put in place.
fn beside(dir: &Path) -> PathBuf {
    dir.join(".tmp")
}
