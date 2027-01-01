//! Retrying a catalog or object-store call that failed transiently, the way cloud APIs ask callers to:
//! capped exponential backoff with full jitter, the server's `Retry-After` when it sends one, a rate limit
//! waited out in seconds rather than milliseconds, and a process-wide retry budget so that when a quota is
//! spent every caller doesn't keep spending it (the token bucket the AWS SDKs' standard retry mode uses).
//! A caller that already retries the whole operation runs the inner calls [`without_retries`], so retries
//! happen at one layer only.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use anyhow::Result;
use rand::Rng;

/// Retries after the first attempt.
const MAX_RETRIES: u32 = 5;
/// First wait after a 5xx or a dropped connection: a blip, usually over at once.
const BLIP_BASE: Duration = Duration::from_millis(50);
/// First wait after a rate limit or quota: those windows are a second to a minute.
const THROTTLE_BASE: Duration = Duration::from_secs(1);
/// No single wait is longer, whatever the attempt or the server's `Retry-After`.
const MAX_WAIT: Duration = Duration::from_secs(32);
/// A call's whole time, retries and waits included: a retry that would end past it isn't made. Reads sit
/// behind these calls and fall back to what is cached, so it stays near a blip's worst case; the server's
/// start waits out a longer outage in its own loop ([`backoff`]).
const DEADLINE: Duration = Duration::from_secs(3);

/// The retry budget: each retry takes [`RETRY_COST`], a first-try success returns one token and a success
/// after retries returns what they took. Empty, a failure is returned at once.
const BUDGET: u32 = 500;
const RETRY_COST: u32 = 5;
static TOKENS: AtomicU32 = AtomicU32::new(BUDGET);

tokio::task_local! {
    static NO_RETRY: ();
}

/// Object stores and catalogs answer some requests with transient 5xx / throttling errors and
/// expect a retry. Anything else (not found, denied, a commit conflict) is returned at once.
pub fn is_transient(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    is_throttled_text(&text)
        || [
            "status: 500",
            "status: 502",
            "status: 503",
            "status: 504",
            "InternalError",
            "ServiceUnavailable",
            "Connection reset",
            "connection error",
        ]
        .iter()
        .any(|m| text.contains(m))
}

/// An append that failed because its table was deleted and made again meanwhile ([`send_again`]).
pub(crate) const MADE_AGAIN: &str = "nothing was saved: this memory was deleted and made again while it was being saved. Send it again";

/// An append that may have landed, on a table that can no longer tell: its unnamed files were deleted since, or it was
/// rewritten ([`send_again`]).
pub(crate) const OUTCOME_UNKNOWN: &str = "it isn't known whether this was saved. Send it again";

/// An append that may have landed, or may land yet, where its table couldn't be read to tell: the ledger's row of a
/// commit, or a table's rows. Apart from [`OUTCOME_UNKNOWN`], after which a commit is made again here under a new id:
/// the ledger may name this one, and a catalog that doesn't answer isn't asked again for each commit of a batch.
pub(crate) const MAY_BE_SAVED: &str =
    "it isn't known whether this was saved, and it may be yet. Send it again";

/// An append to a table some of whose files are gone, as while its memory is being deleted ([`send_again`]).
pub(crate) const FILES_GONE: &str =
    "nothing was saved: files of this memory are gone, as while it is being deleted. Send it again";

/// Any use of a memory one of whose tables has no metadata file ([`crate::missing`]).
pub const TABLE_GONE: &str = "this memory can't be read or written now: a file of it is missing, and has to be put back. Nothing was saved. Send it again later";

/// Whether `e` is [`FILES_GONE`].
pub fn files_gone(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains(FILES_GONE)
}

/// A read that met [`FILES_GONE`]'s table ([`is_swept`]) after the tries a compaction needs.
pub const UNREADABLE: &str = "this memory can't be read just now: files of it are gone, as while it is being deleted. Send it again";

/// What a read is told that met a table whose files are gone ([`is_swept`]).
pub fn unreadable(e: &anyhow::Error) -> &'static str {
    match crate::missing::is_missing(e) {
        true => TABLE_GONE,
        false => UNREADABLE,
    }
}

/// A commit one of whose tables may hold its rows ([`MAY_BE_SAVED`]): it never got to the ledger, so nothing names them
/// and no one reads them. Not made again here either, for the same reason.
pub(crate) const NOT_SAVED: &str = "nothing was saved: the storage failed. Send it again";

/// A commit whose ledger row wasn't sent within [`crate::SAVED_WITHIN`] of its rows. Not made again here, and nothing of it
/// is sent after this.
pub(crate) const TOO_LATE: &str = "nothing was saved: this took too long. Send it again";

/// `e`, of a commit's rows, before its ledger row: [`NOT_SAVED`] where it is [`MAY_BE_SAVED`].
pub(crate) fn unnamed(e: anyhow::Error) -> anyhow::Error {
    match may_be_saved(&e) {
        true => heard(anyhow::anyhow!(
            "{NOT_SAVED}: {}",
            format!("{e:#}").replace(MAY_BE_SAVED, "its rows may be written")
        )),
        false => e,
    }
}

/// `e`, which failed a commit before its row was sent to the ledger: [`NOT_SAVED`] where the storage failed.
/// Throttled, it stays as it is, with the wait it names.
pub(crate) fn unread(e: anyhow::Error) -> anyhow::Error {
    match is_transient(&e) && !is_throttled(&e) && send_again(&e).is_none() {
        true => heard(anyhow::anyhow!("{NOT_SAVED}: {e:#}")),
        false => e,
    }
}

/// Whether `e` is [`MAY_BE_SAVED`].
pub(crate) fn may_be_saved(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains(MAY_BE_SAVED)
}

/// A write in the name of someone forgotten since it began ([`crate::forgets`]), to them.
pub const FORGOTTEN: &str = "nothing was saved: you were removed from this org while this was being saved. If you have been invited again, send it again";

/// A write to an org or a team deleted since it began ([`crate::offboard::Making`]), or cleared
/// ([`crate::own_rows`]). Not to be sent again: one of the same name made since is another's.
pub const DELETED: &str = "nothing was saved: this memory was deleted while this was being saved";

/// A write to an org whose memory is being cleared ([`crate::own_rows`]).
pub(crate) const CLEARING: &str =
    "nothing was saved: this memory is being cleared. Send it again in a minute";

/// Whether `e` is a refusal that sending again doesn't change: [`FORGOTTEN`] or [`DELETED`], as its sender is told.
pub fn refused_for_good(e: &anyhow::Error) -> Option<&'static str> {
    let text = format!("{e:#}");
    [FORGOTTEN, DELETED].into_iter().find(|m| text.contains(m))
}

/// A write that holds something of someone forgotten since it began ([`crate::forgets`]), to whoever else sent it.
pub(crate) const NAMES_FORGOTTEN: &str = "nothing was saved: someone this is from was removed from this org while it was being saved. Send it again";

/// A write that couldn't be checked against the forgets of its org ([`crate::forgets`]).
pub(crate) const NOT_CHECKED: &str =
    "nothing was saved: who is in this org couldn't be read just now. Send it again";

/// What a request is told that failed because the catalog or the object store did ([`is_transient`]): nothing it asked
/// was wrong, and the same request can go through later. Never the error's own words, which name a table.
pub const NOT_ANSWERING: &str = "the storage isn't answering just now. Send it again";

/// What an error's `text` says of the storage and nothing else of it: that it failed ([`is_transient`]) or is throttled
/// ([`is_throttled`]), with the wait it named ([`crate::wait_hint`]). None for any other error.
pub(crate) fn kind_of(text: &str) -> Option<String> {
    let status = match is_throttled_text(text) {
        true => 429,
        false => is_transient(&anyhow::anyhow!(text.to_string())).then_some(503)?,
    };
    let wait = retry_after(text).map(|w| format!(", \"retry-after\": \"{}\"", w.as_secs().max(1)));
    Some(format!("status: {status}{}", wait.unwrap_or_default()))
}

/// The seconds a sender is told to wait before it sends again ([`send_again`]).
pub const SEND_AGAIN_SECS: u64 = 5;

/// What to tell a sender whose save failed in a way only sending it again settles, or None. Sent again it is a new save,
/// checked again. Told by its text, as a group commit hands its callers errors as text.
pub fn send_again(e: &anyhow::Error) -> Option<&'static str> {
    says_send_again(&format!("{e:#}"))
}

/// [`send_again`] of an error's text.
pub(crate) fn says_send_again(text: &str) -> Option<&'static str> {
    [
        MADE_AGAIN,
        OUTCOME_UNKNOWN,
        MAY_BE_SAVED,
        NOT_SAVED,
        TOO_LATE,
        FILES_GONE,
        NAMES_FORGOTTEN,
        NOT_CHECKED,
        CLEARING,
        TABLE_GONE,
    ]
    .into_iter()
    .find(|m| text.contains(m))
}

tokio::task_local! {
    /// What [`send_again`] says of an error a request's work ran into ([`watching`]).
    static HEARD: std::cell::Cell<Option<&'static str>>;
}

/// `e`, noted for the request it failed ([`watching`]) when only sending again settles it.
pub fn heard(e: anyhow::Error) -> anyhow::Error {
    if let Some(m) = send_again(&e).or_else(|| refused_for_good(&e)) {
        let _ = HEARD.try_with(|h| h.set(Some(m)));
    }
    e
}

/// `fut` (a request's work), and what to tell its sender if a save of its failed so that it should be sent again
/// ([`send_again`]), or was refused ([`refused_for_good`]): a handler that answers it as a failure (500) is answered that instead.
pub async fn watching<F: std::future::Future>(fut: F) -> (F::Output, Option<&'static str>) {
    HEARD
        .scope(Default::default(), async {
            let out = fut.await;
            (out, HEARD.with(|h| h.take()))
        })
        .await
}

/// A file of a table that is no longer there because a compaction deleted it: a rewrite's sweep deletes the files
/// of the snapshots it replaced as soon as its swap lands, so a table loaded just before then (by another server)
/// names manifest lists, manifests and data files that are gone. Loaded again, the table names the compacted ones.
/// Object stores answer it as not found (opendal's `NotFound`, S3's `NoSuchKey`).
pub fn is_swept(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    text.contains("NotFound (persistent)") || text.contains("NoSuchKey")
}

/// A rate limit or spent quota (BigLake's catalog answers a burst of calls with 429 RESOURCE_EXHAUSTED; opendal
/// names a storage write it gave up on `RateLimited`).
pub fn is_throttled(e: &anyhow::Error) -> bool {
    is_throttled_text(&format!("{e:#}"))
}

fn is_throttled_text(text: &str) -> bool {
    [
        "status: 429",
        "Too Many Requests",
        "RESOURCE_EXHAUSTED",
        "SlowDown",
        "RateLimited (",
    ]
    .iter()
    .any(|m| text.contains(m))
}

/// How long to wait before retry number `retry` (0 for the first) after `e`: the server's `Retry-After`
/// when it sent one, else full jitter (anywhere from nothing to the step) over a step that doubles from
/// [`THROTTLE_BASE`] for a rate limit or [`BLIP_BASE`] otherwise, capped at [`MAX_WAIT`].
pub fn backoff(e: &anyhow::Error, retry: u32) -> Duration {
    let text = format!("{e:#}");
    if let Some(wait) = retry_after(&text) {
        return wait.min(MAX_WAIT);
    }
    let base = match is_throttled_text(&text) {
        true => THROTTLE_BASE,
        false => BLIP_BASE,
    };
    let step = base.saturating_mul(1 << retry.min(16)).min(MAX_WAIT);
    Duration::from_millis(rand::thread_rng().gen_range(0..=step.as_millis() as u64))
}

/// How long a failed background call holds its place before the next reader may start it again: a few
/// retries' worth of [`backoff`], so callers that each start one don't turn a throttled catalog's every
/// read into a call.
pub fn cooldown(e: &anyhow::Error) -> Duration {
    backoff(e, 3).max(match is_throttled(e) {
        true => THROTTLE_BASE,
        false => BLIP_BASE,
    })
}

/// How long a caller should wait before asking again after a transient `e`, to pass on as its own
/// `Retry-After`: what the upstream asked for when it said, else a rate limit's or a blip's first step.
pub fn wait_hint(e: &anyhow::Error) -> Duration {
    let text = format!("{e:#}");
    match retry_after(&text) {
        Some(w) => w.clamp(Duration::from_secs(1), MAX_WAIT),
        None if is_throttled_text(&text) => Duration::from_secs(5),
        None => Duration::from_secs(1),
    }
}

/// `Retry-After` from the response headers an error quotes: delay-seconds or an HTTP date (RFC 9110).
fn retry_after(text: &str) -> Option<Duration> {
    let lower = text.to_ascii_lowercase();
    let at = lower.find("\"retry-after\": \"")? + "\"retry-after\": \"".len();
    let value = &text[at..at + text[at..].find('"')?];
    if let Ok(secs) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let when = chrono::DateTime::parse_from_rfc2822(value.trim()).ok()?;
    (when.with_timezone(&chrono::Utc) - chrono::Utc::now())
        .to_std()
        .ok()
}

fn take(cost: u32) -> bool {
    let took = TOKENS
        .try_update(Ordering::AcqRel, Ordering::Acquire, |t| t.checked_sub(cost))
        .is_ok();
    if !took && !SPENT.swap(true, Ordering::AcqRel) {
        eprintln!(
            "memstore: retry budget spent: transient failures return at once until calls succeed again"
        );
    }
    took
}

fn give(n: u32) {
    let _ = TOKENS.try_update(Ordering::AcqRel, Ordering::Acquire, |t| {
        Some((t + n).min(BUDGET))
    });
    if TOKENS.load(Ordering::Acquire) >= RETRY_COST && SPENT.swap(false, Ordering::AcqRel) {
        eprintln!("memstore: retry budget refilling: transient failures are retried again");
    }
}

/// The budget ran out and that was said: said once each way, not once a call.
static SPENT: AtomicBool = AtomicBool::new(false);

/// `fut` with every [`with_retries`] inside it trying once: for a caller that retries the whole of it.
pub async fn without_retries<F: Future>(fut: F) -> F::Output {
    NO_RETRY.scope((), fut).await
}

/// `op`, tried again on a transient failure ([`is_transient`]) after [`backoff`], up to [`MAX_RETRIES`]
/// times, within [`DEADLINE`], and while the retry budget lasts.
pub(crate) async fn with_retries<T, F, Fut>(op: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let once = NO_RETRY.try_with(|_| ()).is_ok();
    let started = std::time::Instant::now();
    let mut taken = 0;
    for retry in 0.. {
        match op().await {
            Err(e) if !once && retry < MAX_RETRIES && is_transient(&e) => {
                let wait = backoff(&e, retry);
                if started.elapsed() + wait > DEADLINE || !take(RETRY_COST) {
                    return Err(e);
                }
                taken += RETRY_COST;
                tokio::time::sleep(wait).await;
            }
            Ok(v) => {
                give(taken.max(1));
                return Ok(v);
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// `op`, which loads a table and reads it, run again when a file of the table is gone ([`is_swept`]): what it loads
/// then names the files that replaced it. A file still gone after a few tries is an error.
pub(crate) async fn with_reloads<T, F, Fut>(op: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut tries = 0;
    loop {
        match op().await {
            Err(e) if is_swept(&e) && !crate::missing::is_missing(&e) && tries < 5 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(20 * tries)).await;
            }
            r => return r,
        }
    }
}
