//! Errors to Sentry, for an operator who wants them in their own Sentry project. Nothing is sent unless
//! `SENTRY_DSN` is set, which is never compiled in (a default install has none), and `SENTRY_ENVIRONMENT` isn't
//! `local`; the alerts match `staging` and `prod` exactly. Only the server and the deployment agent turn it on.

use std::sync::atomic::{AtomicBool, Ordering};

/// Set once the process's runtime is shutting down ([`stopping`]).
static STOPPING: AtomicBool = AtomicBool::new(false);

/// Starts Sentry when the environment asks for it; reporting stops when the guard drops (flushing what's queued).
pub fn init() -> Option<sentry::ClientInitGuard> {
    let (dsn, environment) = wanted(|k| std::env::var(k).ok())?;
    let dsn = match dsn.parse::<sentry::types::Dsn>() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("SENTRY_DSN ignored: {e}");
            return None;
        }
    };
    let mut options = sentry::ClientOptions::default();
    options.dsn = Some(dsn);
    options.environment = Some(environment.into());
    options.release = sentry::release_name!();
    options.send_default_pii = false;
    options.before_send = Some(std::sync::Arc::new(|e| {
        (!torn_down(&e, STOPPING.load(Ordering::Acquire))).then(|| trim(unquoted(e)))
    }));
    Some(sentry::init(options))
}

/// The process is done (a server told to stop has drained and handed its lease over) and its runtime is shutting
/// down: work still running is cut where it stands. Tokio then fails what it polls (a timer: "A Tokio 1.x context
/// was found, but it is being shutdown"; a task's join: `JoinError::Cancelled`, which Lance and DataFusion unwrap),
/// and those panics are the shutdown's, not a bug: on staging they came at the end of every rollout. Still printed,
/// as every panic is; no longer sent.
pub fn stopping() {
    STOPPING.store(true, Ordering::Release);
}

/// Whether `e` is a panic of a runtime shutting down ([`stopping`]), told by its message: a panic of the same kind
/// while the process runs (a task cancelled mid-life) is still sent.
fn torn_down(e: &sentry::protocol::Event<'static>, stopping: bool) -> bool {
    stopping
        && e.exception.values.iter().any(|x| {
            x.mechanism.as_ref().is_some_and(|m| m.ty == "panic")
                && x.value.as_deref().is_some_and(|v| {
                    v.contains("Tokio 1.x context was found, but it is being shutdown")
                        || v.contains("JoinError::Cancelled")
                })
        })
}

/// Takes a panic's message out of `e`: it can quote what was being read. Its location and stack are still sent.
fn unquoted(mut e: sentry::protocol::Event<'static>) -> sentry::protocol::Event<'static> {
    for x in &mut e.exception.values {
        if x.mechanism.as_ref().is_some_and(|m| m.ty == "panic") {
            x.value = Some("a panic: see its stack".into());
        }
    }
    e
}

/// The longest exception message sent: an error's chain can quote what a model or an upstream API answered, or the
/// text being written, and what identifies the failure comes first.
const MAX_MESSAGE: usize = 300;

/// Cuts each exception message to [`MAX_MESSAGE`] characters.
fn trim(mut e: sentry::protocol::Event<'static>) -> sentry::protocol::Event<'static> {
    for x in &mut e.exception.values {
        if let Some(v) = &mut x.value
            && let Some((i, _)) = v.char_indices().nth(MAX_MESSAGE)
        {
            v.truncate(i);
            v.push('…');
        }
    }
    e
}

/// The DSN and environment to report with, if any.
fn wanted(var: impl Fn(&str) -> Option<String>) -> Option<(String, String)> {
    let dsn = var("SENTRY_DSN").filter(|d| !d.is_empty())?;
    let environment = var("SENTRY_ENVIRONMENT").unwrap_or_else(|| "local".into());
    (environment != "local").then_some((dsn, environment))
}

/// A request that failed on the server's side (answered 500), already logged. `what` is the operation in fixed words,
/// never a person or a scope: it names and groups the issue. A no-op without Sentry.
///
/// An org's plan limit ([`crate::limits::LimitReached`]) is the org's answer, not a failure: never sent. A throttled
/// catalog or object store (429) is the upstream's: sent as a warning, one issue per operation. Anything else is
/// grouped by the operation and what failed, with ids, numbers and the response headers an upstream's error quotes
/// left out: those differ every time (the headers' order too), and each difference was an issue of its own (18 for
/// one 403 burst).
pub fn failure(what: &'static str, e: &anyhow::Error) {
    if crate::limits::LimitReached::of(e).is_some() {
        return;
    }
    let throttled = crate::retry::is_throttled(e);
    let (top, root) = (stable(&e.to_string()), stable(&e.root_cause().to_string()));
    sentry::with_scope(
        |s| {
            s.set_tag("op", what);
            if throttled {
                s.set_level(Some(sentry::Level::Warning));
                s.set_fingerprint(Some(&[what, "throttled"]));
            } else {
                s.set_fingerprint(Some(&[what, &top, &root]));
            }
        },
        || sentry_anyhow::capture_anyhow(e),
    );
}

/// `message` as it reads every time it fails the same way: up to an upstream's quoted context (`, context: {status:
/// …, headers: {…}}`), each word that is a number or a hex id (hex digits, at least one a digit) as `#`, at most 120
/// characters.
fn stable(message: &str) -> String {
    let cut = message.find(", context:").unwrap_or(message.len());
    let mut out = String::new();
    let mut word = String::new();
    let end_word = |word: &mut String, out: &mut String| {
        let id =
            word.chars().any(|c| c.is_ascii_digit()) && word.chars().all(|c| c.is_ascii_hexdigit());
        out.push_str(if id { "#" } else { word });
        word.clear();
    };
    for c in message[..cut].chars() {
        if c.is_ascii_alphanumeric() {
            word.push(c);
        } else {
            end_word(&mut word, &mut out);
            out.push(c);
        }
    }
    end_word(&mut word, &mut out);
    out.chars().take(120).collect()
}
