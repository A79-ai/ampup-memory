//! Who was signed in on this machine, and since when: what an agent's logs don't say, so that each call in them is
//! counted for the one person who made it ([`crate::usage`]).
//!
//! One file, a line a change: when (ms), and the account, by a digest of its server, org and person; `-` where nobody
//! known was. It never leaves this machine. A hook writes it as it starts, which is before the calls it is for
//! ([`seen`]), and so does a collection. What signs someone in or out, or changes the org, says only that the last
//! account is over ([`changed`]), as the hooks' environment may name another memory than its own does.
//!
//! Nothing is guessed: what was used before the first line, or between an account last seen and another found in its
//! place without a word, is nobody's known.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;
use std::time::SystemTime;

use sha2::Digest;

use crate::hook::Client;

/// The most the file grows to before what is past use is dropped from it ([`prune`]).
const LONG: u64 = 256 * 1024;

fn file() -> PathBuf {
    crate::client::config_dir().join("usage").join("signed-in")
}

pub(crate) fn ms(t: SystemTime) -> i64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

pub(crate) fn digest(of: &str) -> String {
    let all = sha2::Sha256::digest(of.as_bytes());
    all[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// The account `client` signs as; none where it signs as nobody.
pub(crate) fn account(client: &Client) -> Option<String> {
    let (server, org) = client.place();
    let who = client.signs_as()?.trim();
    // As the memory compares people: an address in any case, any other name as it is written.
    let who = match who.contains('@') {
        true => who.to_ascii_lowercase(),
        false => who.to_string(),
    };
    let org = org.unwrap_or_default();
    Some(digest(&format!("{server}\n{org}\n{who}")))
}

/// The accounts that were signed in, from when (ms) each, in order.
#[derive(Default)]
pub(crate) struct SignIns(Vec<(i64, Option<String>)>);

impl SignIns {
    /// Fails where there is a list that can't be read: that isn't one that says nothing.
    pub(crate) fn read() -> std::io::Result<Self> {
        let text = match std::fs::read_to_string(file()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            t => t?,
        };
        let mut all: Vec<(i64, Option<String>)> = text
            .lines()
            .filter_map(|l| l.split_once(' '))
            .filter_map(|(at, who)| Some((at.parse().ok()?, (who != "-").then(|| who.to_string()))))
            .collect();
        all.sort_by_key(|(at, _)| *at);
        Ok(Self(all))
    }

    /// When the first was written: what came before is nobody's known.
    pub(crate) fn from(&self) -> Option<i64> {
        self.0.first().map(|(at, _)| *at)
    }

    /// The stretches one of `accounts` was signed in, up to `now`.
    pub(crate) fn stretches(&self, accounts: &BTreeSet<String>, now: i64) -> Vec<(i64, i64)> {
        let ends = self.0.iter().skip(1).map(|(at, _)| *at).chain([i64::MAX]);
        (self.0.iter().zip(ends))
            .filter(|((_, who), _)| who.as_ref().is_some_and(|w| accounts.contains(w)))
            .map(|((from, _), to)| (*from, to.min(now)))
            .filter(|(from, to)| from < to)
            .collect()
    }
}

fn add(lines: &str) -> std::io::Result<std::fs::File> {
    let file = file();
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut f = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&file)?;
    if !lines.is_empty() {
        // In one write, as more than one hook may be at it.
        f.write_all(lines.as_bytes())?;
    }
    Ok(f)
}

/// A hook, or a collection, runs as `client` now. The file's own time says when its last account was last seen.
pub(crate) fn seen(client: &Client) {
    let now = SystemTime::now();
    let last_seen = std::fs::metadata(file()).and_then(|m| m.modified()).ok();
    let who = account(client);
    // Not read, the next hook sees to it.
    let Ok(mut list) = SignIns::read() else {
        return;
    };
    let line = match list.0.pop() {
        Some((_, last)) if last == who => String::new(),
        // Another, with nothing said of the change: whose it was since the last was seen isn't known.
        Some((_, Some(_))) => {
            let since = last_seen.unwrap_or(now).min(now);
            format!("{} -\n{}", ms(since), written(now, &who))
        }
        _ => written(now, &who),
    };
    // Not written, the next hook does.
    let _ = add(&line).and_then(|f| f.set_modified(now));
}

fn written(at: SystemTime, who: &Option<String>) -> String {
    format!("{} {}\n", ms(at), who.as_deref().unwrap_or("-"))
}

/// Someone is about to sign in or out, or to take up another org: the account before is over, and the next hook says
/// who is now. Said before it is done, so that it never comes after a hook of the next one's.
pub(crate) fn changed() {
    if SignIns::read().is_ok_and(|l| matches!(l.0.last(), Some((_, Some(_))))) {
        let _ = add(&written(SystemTime::now(), &None));
    }
}

/// Drops what no collection reads any more, the account of the time `before` (ms) kept.
pub(crate) fn prune(before: i64) {
    let file = file();
    if std::fs::metadata(&file).map_or(0, |m| m.len()) < LONG {
        return;
    }
    let Ok(SignIns(all)) = SignIns::read() else {
        return;
    };
    let first = all.partition_point(|(at, _)| *at <= before).max(1) - 1;
    let text: String = all[first..]
        .iter()
        .map(|(at, who)| format!("{at} {}\n", who.as_deref().unwrap_or("-")))
        .collect();
    let tmp = file.with_extension("tmp");
    let _ = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &file));
}
