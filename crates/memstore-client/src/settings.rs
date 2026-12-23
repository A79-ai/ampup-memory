//! The settings read from the environment, in one table, with one reader.
//!
//! [`TABLE`] holds each setting's name, type, default, one line on what it does and whether it is a secret. A value
//! that doesn't parse stops the engine before it does anything ([`check`]), naming the setting and what was
//! expected, and never a secret's value. A blank value is an unset one.
//!
//! A new setting goes in the table and in docs/guide/configuration.md: CI (`.github/scripts/repo-rules.py`) refuses
//! one read anywhere else, and one the guide doesn't name. The settings not moved here yet are listed there, and
//! that list only shrinks.
//!
//! A setting that is taken away gets a row in [`REMOVED`], which says what happens to a server that still sets it.
//!
//! A number that is no setting but that a test must change is [`fixed`]: a constant, except in a debug build.

use std::str::FromStr;
use std::sync::OnceLock;

use crate::naming::{old_env_name, set_by_old_name};

/// How a setting's value is read, and what is said of one that can't be.
pub struct Kind<T> {
    expected: &'static str,
    parse: fn(&str) -> Option<T>,
}

const fn whole<T: FromStr>() -> Kind<T> {
    Kind {
        expected: "a whole number, 0 or more",
        parse: |v| v.parse().ok(),
    }
}

const fn positive<T: FromStr + PartialOrd + From<u8>>() -> Kind<T> {
    Kind {
        expected: "a whole number above 0",
        parse: |v| v.parse().ok().filter(|n| *n > T::from(0)),
    }
}

/// At least `AT`, as `expected` says.
const fn at_least<const AT: usize>(expected: &'static str) -> Kind<usize> {
    Kind {
        expected,
        parse: |v| v.parse().ok().filter(|n| *n >= AT),
    }
}

const NUMBER: Kind<f64> = Kind {
    expected: "a number",
    parse: |v| v.parse().ok().filter(|n: &f64| n.is_finite()),
};

const POSITIVE_NUMBER: Kind<f64> = Kind {
    expected: "a number above 0",
    parse: |v| v.parse().ok().filter(|n: &f64| n.is_finite() && *n > 0.0),
};

const SWITCH: Kind<bool> = Kind {
    expected: "on or off (or 1 or 0, true or false, yes or no)",
    parse: |v| match v.to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "yes" => Some(true),
        "off" | "0" | "false" | "no" => Some(false),
        _ => None,
    },
};

const TEXT: Kind<String> = Kind {
    expected: "text",
    parse: |v| Some(v.to_string()),
};

/// One setting: a row of [`TABLE`].
pub struct Setting<T: 'static> {
    /// The variable, `AMPUP_MEMORY_…`.
    pub name: &'static str,
    kind: Kind<T>,
    /// None where the default depends on the machine or on another setting, or is that nothing is set.
    default: Option<T>,
    /// What it does, in a line.
    pub doc: &'static str,
    /// Its value is never printed.
    pub secret: bool,
}

impl<T: Clone> Setting<T> {
    /// Its value, none where it isn't set (or is blank). [`check`] has refused a value that doesn't parse before
    /// anything reads one, so here that is a panic, not a default taken in silence.
    pub fn given(&self) -> Option<T> {
        self.read().unwrap_or_else(|e| panic!("{e}"))
    }

    /// Its value, else its default: for a setting whose row has one.
    pub fn get(&self) -> T {
        self.given()
            .or_else(|| self.default.clone())
            .unwrap_or_else(|| {
                panic!(
                    "{} has no default of its own: read it with given()",
                    self.name
                )
            })
    }

    /// Read from the environment each time: a test sets a variable after the process has started.
    fn read(&self) -> Result<Option<T>, String> {
        let Some(v) = std::env::var_os(self.name) else {
            return Ok(None);
        };
        // Not UTF-8: no setting's value.
        let text = v.to_string_lossy();
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        let value = v.to_str().and_then(|v| (self.kind.parse)(v.trim()));
        value.map(Some).ok_or_else(|| {
            let named = match set_by_old_name(self.name) {
                true => format!("{} (set as {})", self.name, old_env_name(self.name)),
                false => self.name.to_string(),
            };
            let not = match self.secret {
                true => "not what it is set to".to_string(),
                false => format!("not {text:?}"),
            };
            format!("{named} must be {}, {not}", self.kind.expected)
        })
    }
}

/// Any [`Setting`], whatever its type.
pub trait Row: Sync {
    fn name(&self) -> &'static str;
    /// What is wrong with the value it is set to.
    fn wrong(&self) -> Option<String>;
}

impl<T: Clone + Sync> Row for Setting<T> {
    fn name(&self) -> &'static str {
        self.name
    }
    fn wrong(&self) -> Option<String> {
        self.read().err()
    }
}

/// `NAME = "AMPUP_MEMORY_NAME": type, how it is read, its default, whether it is a secret, what it does;` a row.
macro_rules! settings {
    ($($id:ident = $name:literal: $t:ty, $kind:expr, $default:expr, $secret:ident, $doc:literal;)*) => {
        $(#[doc = $doc] pub static $id: Setting<$t> = Setting {
            name: $name,
            kind: $kind,
            default: $default,
            doc: $doc,
            secret: settings!(@ $secret),
        };)*
        /// Every setting read here.
        pub static TABLE: &[&dyn Row] = &[$(&$id),*];
    };
    (@ secret) => { true };
    (@ plain) => { false };
}

settings! {
    // Server.
    MAX_STALENESS_MS = "AMPUP_MEMORY_MAX_STALENESS_MS": u64, whole(), Some(1000), plain, "How stale a cached read may be before a background refresh, in milliseconds.";
    CATALOG_REFRESH_SECS = "AMPUP_MEMORY_CATALOG_REFRESH_SECS": u64, whole(), Some(300), plain, "How often the catalog connection is rebuilt for fresh tokens.";
    STORAGE_REQUESTS = "AMPUP_MEMORY_STORAGE_REQUESTS": usize, positive(), Some(64), plain, "Object-store requests in flight per process.";
    MEMORY_BYTES = "AMPUP_MEMORY_MEMORY_BYTES": u64, whole(), None, plain, "The memory the process may use; unset, its container's limit.";
    KEEP_WARM_SECS = "AMPUP_MEMORY_KEEP_WARM_SECS": u64, whole(), Some(20), plain, "How often scopes read lately are kept warm; 0 never.";
    BACKGROUND_CATALOG_READS_PER_MIN = "AMPUP_MEMORY_BACKGROUND_CATALOG_READS_PER_MIN": f64, NUMBER, Some(0.0), plain, "Catalog loads background work may make a minute; 0 for no limit.";
    HEAP_PROFILE_SECS = "AMPUP_MEMORY_HEAP_PROFILE_SECS": u64, whole(), Some(0), plain, "How often the heap's largest allocation sites are logged; 0 never.";
    AUDIT_SINK_TOKEN = "AMPUP_MEMORY_AUDIT_SINK_TOKEN": String, TEXT, None, secret, "The bearer token sent to an https audit sink.";
    HELD_DAYS = "AMPUP_MEMORY_HELD_DAYS": f64, POSITIVE_NUMBER, Some(14.0), plain, "Days a held key's writes wait for approval before they are dropped.";
    HELD_MAX = "AMPUP_MEMORY_HELD_MAX": usize, whole(), Some(200), plain, "The most writes one held key may have waiting.";
    // Administering a local server.
    ADMIN_KEY = "AMPUP_MEMORY_ADMIN_KEY": String, TEXT, None, secret, "A server's admin key: what a local server's first start makes its own from, and what the client signs in with.";
    ADMIN_URL = "AMPUP_MEMORY_ADMIN_URL": String, TEXT, None, plain, "The server `ampup-memory-client admin` administers, with AMPUP_MEMORY_ADMIN_KEY; unset, the one saved by admin login.";
    ADMIN_ALLOW_HTTP = "AMPUP_MEMORY_ADMIN_ALLOW_HTTP": bool, SWITCH, Some(false), plain, "Let the client send AMPUP_MEMORY_ADMIN_KEY to another machine over plain http.";
    // Models.
    EXTRACT_PARALLEL = "AMPUP_MEMORY_EXTRACT_PARALLEL": usize, positive(), Some(8), plain, "Extraction requests in flight at once.";
    MODEL_TIMEOUT_SECS = "AMPUP_MEMORY_MODEL_TIMEOUT_SECS": u64, whole(), Some(600), plain, "The longest one model request or CLI run may take, reply included.";
    // Embeddings and search.
    EMBED_QUERY_TIMEOUT_MS = "AMPUP_MEMORY_EMBED_QUERY_TIMEOUT_MS": u64, whole(), Some(1000), plain, "How long one try at embedding a search's query through an API may take.";
    EMBED_INPUT_BYTES = "AMPUP_MEMORY_EMBED_INPUT_BYTES": usize, at_least::<MIN_EMBED_INPUT_BYTES>("a whole number, 3000 or more"), None, plain, "The most bytes one embedding input holds before it is cut; unset, by the model's own limit.";
    INDEX_CACHE_BYTES = "AMPUP_MEMORY_INDEX_CACHE_BYTES": usize, whole(), None, plain, "Memory for search index files; unset, 1 GiB or a tenth of the memory limit if that is less.";
    INDEX_RQ_BITS = "AMPUP_MEMORY_INDEX_RQ_BITS": usize, whole(), Some(0), plain, "Bits a dimension of a compressed vector index; 0 builds the uncompressed kind.";
    // Advice and sessions.
    ADVICE_SECS = "AMPUP_MEMORY_ADVICE_SECS": u64, whole(), Some(600), plain, "How often the server learns advice.";
    ADVICE_MIN_NEW = "AMPUP_MEMORY_ADVICE_MIN_NEW": u64, whole(), Some(10), plain, "New rewarded runs before a learn.";
    ADVICE_PERSONAL_MAX = "AMPUP_MEMORY_ADVICE_PERSONAL_MAX": usize, whole(), None, plain, "People whose own advice one round learns; 0 none, unset everyone.";
    SESSION_SWEEP_SECS = "AMPUP_MEMORY_SESSION_SWEEP_SECS": u64, whole(), Some(60), plain, "How often idle sessions are ended and ended ones judged.";
    SESSION_FLUSH_SECS = "AMPUP_MEMORY_SESSION_FLUSH_SECS": u64, positive(), Some(60), plain, "How often held session rows are committed.";
    SESSION_ENDS_AT_ONCE = "AMPUP_MEMORY_SESSION_ENDS_AT_ONCE": usize, positive(), Some(4), plain, "Session ends read at once; the rest are asked to come back.";
    SESSIONS_PER_DAY = "AMPUP_MEMORY_SESSIONS_PER_DAY": usize, whole(), Some(10_000), plain, "Sessions one person may start in a scope in a day.";
    LOG_PER_DAY = "AMPUP_MEMORY_LOG_PER_DAY": usize, whole(), Some(50_000), plain, "Answers, runs, ratings and rewards one person may log in a scope in a day.";
    // Memory of what users say.
    PROFILE = "AMPUP_MEMORY_PROFILE": bool, SWITCH, Some(false), plain, "Fold each person's notes into a profile where no org or team says.";
    TRANSCRIPTS = "AMPUP_MEMORY_TRANSCRIPTS": bool, SWITCH, Some(true), plain, "Keep coding-agent sessions' whole transcripts where no org or team says.";
}

/// The least [`EMBED_INPUT_BYTES`] may be.
pub const MIN_EMBED_INPUT_BYTES: usize = 3_000;

/// Refuses to go on where a setting's value doesn't parse, or a setting that restricted something is gone
/// ([`Gone::Refused`]): one error naming every such setting. The engine calls it first in `main`, before anything
/// reads a setting.
pub fn check() -> Result<(), String> {
    let mut wrong: Vec<String> = TABLE.iter().filter_map(|s| s.wrong()).collect();
    wrong.extend(found().refused.iter().cloned());
    match wrong.is_empty() {
        true => Ok(()),
        false => Err(format!(
            "won't start with these settings:\n  {}",
            wrong.join("\n  ")
        )),
    }
}

/// What became of a setting that is gone.
pub enum Gone {
    /// Nothing reads it, and nothing is lost by that but a choice of number: what holds now.
    Now(&'static str),
    /// Another setting took it over: `value` is that setting's value for the old one's, none where it asks for what
    /// holds anyway. Honoured for two releases.
    Merged {
        into: &'static str,
        value: fn(&str) -> Option<String>,
    },
    /// It kept something from happening, which ignoring it would let happen: refused where `restricts` says of its
    /// value that it did, and then `instead` says what to set. Any other value is only said to be gone.
    Refused {
        restricts: fn(&str) -> bool,
        instead: &'static str,
    },
}

/// The settings taken away, by their new names (their `MEMSTORE_` spellings are read as those by then). A row goes in
/// with the change that stops reading the setting, never before: until then it still works. A name that is in neither
/// table is never mentioned: other programs' variables share the prefix.
static REMOVED: &[(&str, Gone)] = &[
    (
        "AMPUP_MEMORY_RANK_JUDGED",
        Gone::Now("no model ranks a search"),
    ),
    (
        "AMPUP_MEMORY_RANK_JUDGED_PER_REQUEST",
        Gone::Now("no model ranks a search"),
    ),
    (
        "AMPUP_MEMORY_RANK_STEP_EMPTY_BELOW",
        Gone::Now("a search has no least score"),
    ),
    (
        "AMPUP_MEMORY_RECALL_JUDGE",
        Gone::Now("no model judges what is recalled"),
    ),
    (
        "AMPUP_MEMORY_SHARED_ANSWERS",
        Gone::Now("each server keeps its own answers"),
    ),
    (
        "AMPUP_MEMORY_SHARED_ANSWERS_CLASSES",
        Gone::Now("each server keeps its own answers"),
    ),
    (
        "AMPUP_MEMORY_VIS_ORACLE",
        Gone::Now("this check runs in debug builds alone"),
    ),
    (
        "AMPUP_MEMORY_OWNERS_ORACLE",
        Gone::Now("this check runs in debug builds alone"),
    ),
    (
        "AMPUP_MEMORY_GOVERNANCE_ORACLE",
        Gone::Now("this check runs in debug builds alone"),
    ),
    (
        "AMPUP_MEMORY_CONFLICTS_ORACLE",
        Gone::Now("this check runs in debug builds alone"),
    ),
    (
        "AMPUP_MEMORY_SOURCES_ORACLE",
        Gone::Now("this check runs in debug builds alone"),
    ),
    (
        "AMPUP_MEMORY_PROPOSALS_SHADOW",
        Gone::Now("this check runs in debug builds alone"),
    ),
    (
        "AMPUP_MEMORY_CHECK_PLAN",
        Gone::Now("this check runs in debug builds alone"),
    ),
    (
        "AMPUP_MEMORY_STOP_AFTER_REWRITE",
        Gone::Now("no release stops a purge halfway"),
    ),
    (
        "AMPUP_MEMORY_STOP_BEFORE_REWRITE",
        Gone::Now("no release stops a purge halfway"),
    ),
    (
        "AMPUP_MEMORY_GOOGLE_API",
        Gone::Now("Google's own addresses are called"),
    ),
    (
        "AMPUP_MEMORY_SNOWFLAKE_API",
        Gone::Now("SNOWFLAKE_HOST is called"),
    ),
    (
        "AMPUP_MEMORY_SPCS_TOKEN_FILE",
        Gone::Now("the token is read where Snowflake puts it"),
    ),
    (
        "AMPUP_MEMORY_INDEX_DUMP",
        Gone::Now("the inputs aren't written out"),
    ),
    (
        "AMPUP_MEMORY_INDEX_DUMP_ONLY",
        Gone::Now("the inputs aren't written out"),
    ),
    (
        "AMPUP_MEMORY_PERSONAL_TEST_CIMD_ROOT",
        Gone::Now("the system's roots are trusted"),
    ),
    (
        "AMPUP_MEMORY_LOGIN_ORG_FROM_ENV",
        Gone::Now("an org given to join is the person's choice"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_TRIAL",
        Gone::Now("a rewritten note's trial splits sessions about in half"),
    ),
    (
        "AMPUP_MEMORY_AGGREGATES_COMPACT",
        Gone::Now(
            "nothing writes per-subject summaries, and AMPUP_MEMORY_COMPACT covers the old ones",
        ),
    ),
    (
        "AMPUP_MEMORY_AGGREGATES_KEEP_SECS",
        Gone::Now("nothing writes per-subject summaries"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_RECUR_SESSIONS",
        Gone::Now("nothing counts a note's lessons said again"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_RECUR_MIN",
        Gone::Now("nothing counts a note's lessons said again"),
    ),
];

/// What the process's environment holds of [`REMOVED`].
#[derive(Debug, Default)]
struct Found {
    /// A line for each, with no value in it.
    notes: Vec<String>,
    /// Why the engine won't start.
    refused: Vec<String>,
}

static FOUND: OnceLock<Found> = OnceLock::new();

fn found() -> &'static Found {
    static NONE: Found = Found {
        notes: Vec::new(),
        refused: Vec::new(),
    };
    FOUND.get().unwrap_or(&NONE)
}

/// A line for each setting this process is given that is gone, for `/doctor`: its name and what holds now.
pub fn removed_notes() -> &'static [String] {
    &found().notes
}

/// What is said of setting `name` (its new name) if it is gone, for a support report on another process's settings.
pub fn removed_note(name: &str) -> Option<String> {
    let (_, gone) = REMOVED.iter().find(|(n, _)| *n == name)?;
    Some(match gone {
        Gone::Now(now) => format!("{name} is no longer a setting: {now}"),
        Gone::Merged { into, .. } => {
            format!(
                "{name} is {into} now (rename it: the old name stops working in a later release)"
            )
        }
        Gone::Refused { instead, .. } => format!("{name} is no longer a setting: {instead}"),
    })
}

/// Finds the settings that are gone in the environment, makes each merged one the setting it became, and says each
/// once on stderr. What must be refused waits for [`check`]: a client or a hook, which reads none of them, goes on.
///
/// # Safety
///
/// It writes the environment: call it before any other thread starts, after the old names are read as the new ones.
pub(crate) unsafe fn adopt_removed() {
    let mut found = Found::default();
    for (name, gone) in REMOVED {
        let Some(v) = std::env::var_os(name) else {
            continue;
        };
        let v = v.to_string_lossy().trim().to_string();
        if v.is_empty() {
            continue;
        }
        match gone {
            Gone::Now(_) => {}
            Gone::Merged { into, value } => {
                if let Some(new) = value(&v) {
                    match std::env::var(into).ok().filter(|s| !s.trim().is_empty()) {
                        None => {
                            // SAFETY: the caller's: no other thread runs yet.
                            unsafe { std::env::set_var(into, new) };
                        }
                        Some(set) if set.trim() == new => {}
                        Some(_) => {
                            found.refused.push(format!(
                                "{name} and {into}, which took it over, say different things: remove {name}"
                            ));
                            continue;
                        }
                    }
                }
                // SAFETY: as above.
                unsafe { std::env::remove_var(name) };
            }
            Gone::Refused { restricts, instead } => {
                if restricts(&v) {
                    found
                        .refused
                        .push(format!("{name} is no longer a setting: {instead}"));
                    continue;
                }
            }
        }
        found.notes.extend(removed_note(name));
    }
    for n in &found.notes {
        eprintln!("{}: {n}", crate::naming::BIN);
    }
    let _ = FOUND.set(found);
}

/// `constant`, or in a debug build what `AMPUP_MEMORY_TEST` gives `key`: a number that is no setting, but that a test
/// has to change (a wait it can't sit through, a limit it can't fill).
pub fn fixed<T: FromStr>(key: &str, constant: T) -> T {
    #[cfg(debug_assertions)]
    if let Some(v) = test(key) {
        return v.parse().unwrap_or_else(|_| {
            panic!("AMPUP_MEMORY_TEST gives {key} {v:?}, which doesn't parse")
        });
    }
    let _ = key;
    constant
}

/// What `AMPUP_MEMORY_TEST` (`key=value;key=value`) gives `key`. Debug builds only: a release has neither this nor the
/// variable's name in it, so whatever calls it is compiled for debug builds alone too.
#[cfg(debug_assertions)]
pub fn test(key: &str) -> Option<String> {
    let all = std::env::var("AMPUP_MEMORY_TEST").ok()?;
    all.split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            p.split_once('=')
                .unwrap_or_else(|| panic!("AMPUP_MEMORY_TEST is key=value;key=value, got {p:?}"))
        })
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim().to_string())
}
