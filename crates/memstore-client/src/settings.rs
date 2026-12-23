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

/// [`SWITCH`], with `whole` for off: how [`CHUNKING`] was first spelled.
const CHUNK_SWITCH: Kind<bool> = Kind {
    expected: SWITCH.expected,
    parse: |v| match v.eq_ignore_ascii_case("whole") {
        true => Some(false),
        false => (SWITCH.parse)(v),
    },
};

const DEDUPE: Kind<&'static str> = Kind {
    expected: "on, build or off",
    parse: |v| match v.to_ascii_lowercase().as_str() {
        "build" => Some("build"),
        v => (SWITCH.parse)(v).map(|on| if on { "on" } else { "off" }),
    },
};

/// One of `WORDS`, in any case.
const fn word(
    expected: &'static str,
    parse: fn(&str) -> Option<&'static str>,
) -> Kind<&'static str> {
    Kind { expected, parse }
}

const SPLITS: Kind<&'static str> = word("train or test", |v| {
    ["train", "test"]
        .into_iter()
        .find(|w| v.eq_ignore_ascii_case(w))
});

const RATE: Kind<&'static str> = word("on, quiet or off", |v| {
    match v.eq_ignore_ascii_case("quiet") {
        true => Some("quiet"),
        false => (SWITCH.parse)(v).map(|on| if on { "on" } else { "off" }),
    }
});

const ANSWERS: Kind<&'static str> = word("on, shadow or off", |v| {
    match v.eq_ignore_ascii_case("shadow") {
        true => Some("shadow"),
        false => (SWITCH.parse)(v).map(|on| if on { "on" } else { "off" }),
    }
});

/// On, off, or `sessions`: what a plugin's MCP entry sets for the bridge, which leaves the hooks on.
const HOOKS_SWITCH: Kind<bool> = Kind {
    expected: "on or off",
    parse: |v| match v.eq_ignore_ascii_case("sessions") {
        true => Some(true),
        false => (SWITCH.parse)(v),
    },
};

const RECALLS: Kind<&'static str> = word("first or every", |v| {
    ["first", "every"]
        .into_iter()
        .find(|w| v.eq_ignore_ascii_case(w))
});

/// Minutes, none for off.
const MINUTES_OR_OFF: Kind<Option<u64>> = Kind {
    expected: "a whole number of minutes, or off",
    parse: |v| match v.eq_ignore_ascii_case("off") {
        true => Some(None),
        false => v.parse().ok().map(|m: u64| (m > 0).then_some(m)),
    },
};

/// `1`, the one value `managed-settings` writes.
const ONE: Kind<bool> = Kind {
    expected: "1 or 0",
    parse: |v| match v {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    },
};

const TRANSCRIBER: Kind<&'static str> = word("elevenlabs or off", |v| {
    ["elevenlabs", "off"]
        .into_iter()
        .find(|w| v.eq_ignore_ascii_case(w))
});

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
    INDEX_URI = "AMPUP_MEMORY_INDEX_URI": String, TEXT, None, plain, "Where search indexes live: a path, gs://… or s3://…; unset, ~/.cache/memstore/index.";
    INDEX_CACHE_BYTES = "AMPUP_MEMORY_INDEX_CACHE_BYTES": usize, whole(), None, plain, "Memory for search index files; unset, 1 GiB or a tenth of the memory limit if that is less.";
    INDEX_RQ_BITS = "AMPUP_MEMORY_INDEX_RQ_BITS": usize, whole(), Some(0), plain, "Bits a dimension of a compressed vector index; 0 builds the uncompressed kind.";
    INDEX_RERANK = "AMPUP_MEMORY_INDEX_RERANK": usize, whole(), Some(0), plain, "Times the rows a vector search wants that it scores again exactly, from a copy on local disk; 0 none.";
    INDEX_PASSAGE_ROWS = "AMPUP_MEMORY_INDEX_PASSAGE_ROWS": usize, whole(), Some(50_000), plain, "Passage rows kept in memory.";
    PASSAGE_DEDUPE = "AMPUP_MEMORY_PASSAGE_DEDUPE": &'static str, DEDUPE, Some("off"), plain, "The passage index that holds each text once: on, off, or build (kept up to date but not read).";
    CHUNKING = "AMPUP_MEMORY_CHUNKING": bool, CHUNK_SWITCH, Some(true), plain, "Index episodes in chunks; off, each whole.";
    // Advice and sessions.
    ADVICE_SECS = "AMPUP_MEMORY_ADVICE_SECS": u64, whole(), Some(600), plain, "How often the server learns advice.";
    ADVICE_MIN_NEW = "AMPUP_MEMORY_ADVICE_MIN_NEW": u64, whole(), Some(10), plain, "New rewarded runs before a learn.";
    ADVICE_PERSONAL_MAX = "AMPUP_MEMORY_ADVICE_PERSONAL_MAX": usize, whole(), None, plain, "People whose own advice one round learns; 0 none, unset everyone.";
    SESSION_SWEEP_SECS = "AMPUP_MEMORY_SESSION_SWEEP_SECS": u64, whole(), Some(60), plain, "How often idle sessions are ended and ended ones judged.";
    SESSION_FLUSH_SECS = "AMPUP_MEMORY_SESSION_FLUSH_SECS": u64, positive(), Some(60), plain, "How often held session rows are committed.";
    SESSION_ENDS_AT_ONCE = "AMPUP_MEMORY_SESSION_ENDS_AT_ONCE": usize, positive(), Some(4), plain, "Session ends read at once; the rest are asked to come back.";
    SESSIONS_PER_DAY = "AMPUP_MEMORY_SESSIONS_PER_DAY": usize, whole(), Some(10_000), plain, "Sessions one person may start in a scope in a day.";
    LOG_PER_DAY = "AMPUP_MEMORY_LOG_PER_DAY": usize, whole(), Some(50_000), plain, "Answers, runs, ratings and rewards one person may log in a scope in a day.";
    // Recordings.
    TRANSCRIBE = "AMPUP_MEMORY_TRANSCRIBE": &'static str, TRANSCRIBER, Some("off"), plain, "The service that transcribes recordings added in Studio: elevenlabs, with ELEVENLABS_API_KEY, or off.";
    TRANSCRIBE_TIMEOUT_SECS = "AMPUP_MEMORY_TRANSCRIBE_TIMEOUT_SECS": u64, whole(), Some(120), plain, "How long transcribing a recording added in one request may take; at least 5.";
    // The deployment agent. Its command line reads these (`env =` in AgentArgs), and says what is wrong with one.
    AGENT_STATE = "AMPUP_MEMORY_AGENT_STATE": String, TEXT, None, plain, "Where the agent keeps its state.";
    AGENT_CREDENTIAL_SECRET = "AMPUP_MEMORY_AGENT_CREDENTIAL_SECRET": String, TEXT, None, plain, "The Kubernetes Secret the credential is mounted from.";
    AGENT_TOFU = "AMPUP_MEMORY_AGENT_TOFU": String, TEXT, None, plain, "Trust the control plane's key on first use where none is pinned.";
    AGENT_IMAGE_REPOSITORY = "AMPUP_MEMORY_AGENT_IMAGE_REPOSITORY": String, TEXT, None, plain, "The only repository the engine may run from.";
    AGENT_EMBED_PROVIDERS = "AMPUP_MEMORY_AGENT_EMBED_PROVIDERS": String, TEXT, None, plain, "The embeddings backends the control plane may choose.";
    AGENT_DRIFT_MODE = "AMPUP_MEMORY_AGENT_DRIFT_MODE": String, TEXT, None, plain, "Report workload drift, or repair it.";
    AGENT_DEPLOYMENT = "AMPUP_MEMORY_AGENT_DEPLOYMENT": String, TEXT, None, plain, "The engine's Deployment.";
    AGENT_CONTAINER = "AMPUP_MEMORY_AGENT_CONTAINER": String, TEXT, None, plain, "The engine's container.";
    AGENT_ALSO_DEPLOYMENTS = "AMPUP_MEMORY_AGENT_ALSO_DEPLOYMENTS": String, TEXT, None, plain, "More Deployments given the engine's version and flags.";
    AGENT_KUBE_API = "AMPUP_MEMORY_AGENT_KUBE_API": String, TEXT, None, plain, "A Kubernetes API other than the in-cluster one, for tests.";
    AGENT_HEALTH_URL = "AMPUP_MEMORY_AGENT_HEALTH_URL": String, TEXT, None, plain, "The engine's health address.";
    AGENT_HEALTH_TOKEN_FILE = "AMPUP_MEMORY_AGENT_HEALTH_TOKEN_FILE": String, TEXT, None, plain, "A file with an admin key for the health address.";
    AGENT_ENGINE_URL = "AMPUP_MEMORY_AGENT_ENGINE_URL": String, TEXT, None, plain, "The engine's address, for support diagnostics.";
    AGENT_ADMIN_KEY_FILE = "AMPUP_MEMORY_AGENT_ADMIN_KEY_FILE": String, TEXT, None, plain, "A file with the engine's admin key, for support diagnostics.";
    AGENT_ROLLOUT_TIMEOUT_SECONDS = "AMPUP_MEMORY_AGENT_ROLLOUT_TIMEOUT_SECONDS": String, TEXT, None, plain, "Seconds a rollout may take before it is rolled back.";
    AGENT_COSIGN_KEY = "AMPUP_MEMORY_AGENT_COSIGN_KEY": String, TEXT, None, plain, "The public key images must be signed with.";
    AGENT_ALLOW_UNSIGNED = "AMPUP_MEMORY_AGENT_ALLOW_UNSIGNED": String, TEXT, None, plain, "Apply images with no signature check where no key is pinned.";
    AGENT_REGISTRY_AUTH = "AMPUP_MEMORY_AGENT_REGISTRY_AUTH": String, TEXT, None, plain, "How signatures are read from the registry.";
    AGENT_REGISTRY_URL = "AMPUP_MEMORY_AGENT_REGISTRY_URL": String, TEXT, None, plain, "A registry API other than the repository's host, for tests.";
    AGENT_SIGNATURE_REPOSITORY = "AMPUP_MEMORY_AGENT_SIGNATURE_REPOSITORY": String, TEXT, None, plain, "The repository the images' signatures are in.";
    CONTROL_PLANE_KEY = "AMPUP_MEMORY_CONTROL_PLANE_KEY": String, TEXT, None, plain, "The control plane's public key, where the credential doesn't pin it.";
    // Memory of what users say.
    PROFILE = "AMPUP_MEMORY_PROFILE": bool, SWITCH, Some(false), plain, "Fold each person's notes into a profile where no org or team says.";
    TRANSCRIPTS = "AMPUP_MEMORY_TRANSCRIPTS": bool, SWITCH, Some(true), plain, "Keep coding-agent sessions' whole transcripts where no org or team says.";
}

/// A setting of what runs on a person's machine, which no command checks first: a value that can't be read stops
/// nothing. It is said on stderr at the start ([`say_unreadable`]), and `unreadable` holds instead: for a switch that
/// limits what is captured, sent or done for the person, the side that does less.
pub struct ClientSetting<T: 'static> {
    setting: Setting<T>,
    /// None: as if it weren't set.
    unreadable: Option<T>,
    /// `unreadable`, as it is said.
    taken_as: &'static str,
}

impl<T: Clone> ClientSetting<T> {
    /// The variable, `AMPUP_MEMORY_…`.
    pub const fn name(&self) -> &'static str {
        self.setting.name
    }

    /// Its value, none where it isn't set (or is blank).
    pub fn given(&self) -> Option<T> {
        self.setting
            .read()
            .unwrap_or_else(|_| self.unreadable.clone())
    }

    /// Its value, else its default: for a setting whose row has one.
    pub fn get(&self) -> T {
        self.given()
            .or_else(|| self.setting.default.clone())
            .unwrap_or_else(|| {
                panic!(
                    "{} has no default of its own: read it with given()",
                    self.setting.name
                )
            })
    }
}

impl<T: Clone + Sync> Row for ClientSetting<T> {
    fn name(&self) -> &'static str {
        self.setting.name
    }
    fn wrong(&self) -> Option<String> {
        let e = self.setting.read().err()?;
        Some(format!("{e}: taken as {}", self.taken_as))
    }
}

/// A row as in [`TABLE`], none of them a secret, with what a value that can't be read is taken as.
macro_rules! client_settings {
    ($($id:ident = $name:literal: $t:ty, $kind:expr, $default:expr, unreadable $un:expr, $taken:literal, $doc:literal;)*) => {
        $(#[doc = $doc] pub static $id: ClientSetting<$t> = ClientSetting {
            setting: Setting { name: $name, kind: $kind, default: $default, doc: $doc, secret: false },
            unreadable: $un,
            taken_as: $taken,
        };)*
        /// Every setting of a person's machine read here. [`check`] leaves them out: a server started from an agent's
        /// environment has them in its own.
        static CLIENT_TABLE: &[&dyn Row] = &[$(&$id),*];
    };
}

client_settings! {
    HOOKS = "AMPUP_MEMORY_HOOKS": bool, HOOKS_SWITCH, Some(true), unreadable Some(false), "off", "Whether the hooks do anything at all.";
    CAPTURE = "AMPUP_MEMORY_CAPTURE": bool, SWITCH, Some(true), unreadable Some(false), "off", "Whether sessions are remembered.";
    STARTER = "AMPUP_MEMORY_STARTER": bool, SWITCH, Some(true), unreadable Some(false), "off", "Whether CLAUDE.md, AGENTS.md and rules files are imported.";
    TASK_CUTS = "AMPUP_MEMORY_TASK_CUTS": bool, SWITCH, Some(true), unreadable Some(false), "off", "Whether a conversation is cut into one session per task, which sends its earlier messages with each new one.";
    SPLIT = "AMPUP_MEMORY_SPLIT": &'static str, SPLITS, None, unreadable Some("test"), "test", "For an eval harness: test sessions read advice and teach nothing; train ones teach.";
    RECALL = "AMPUP_MEMORY_RECALL": &'static str, RECALLS, Some("first"), unreadable None, "first", "Which prompts of a session recall facts: first or every.";
    QUICK_RATE = "AMPUP_MEMORY_QUICK_RATE": &'static str, RATE, Some("on"), unreadable Some("off"), "off", "Whether a bare + or - rates the session (off: it goes to the agent) and whether Stop says so (quiet: not).";
    AUTOANSWER = "AMPUP_MEMORY_AUTOANSWER": &'static str, ANSWERS, None, unreadable Some("off"), "off", "Whether the memory answers in the person's place: on, shadow or off; unset, the saved choice, else shadow.";
    AUTOANSWER_AWAY = "AMPUP_MEMORY_AUTOANSWER_AWAY": Option<u64>, MINUTES_OR_OFF, None, unreadable Some(None), "off", "Minutes without a reply before Claude goes ahead with what it offered, or off; unset, the saved choice, else 10.";
    TEAM_SKILLS = "AMPUP_MEMORY_TEAM_SKILLS": bool, SWITCH, Some(true), unreadable Some(false), "off", "Whether the team's skills are written into Claude Code's skills folder.";
    AIDER = "AMPUP_MEMORY_AIDER": String, TEXT, None, unreadable None, "unset", "The command that runs Aider; unset, aider.";
    AUTOSTART = "AMPUP_MEMORY_AUTOSTART": bool, SWITCH, Some(true), unreadable Some(false), "off", "Whether a session's start may start the local server.";
    PERSONAL = "AMPUP_MEMORY_PERSONAL": bool, SWITCH, None, unreadable None, "unset", "Personal mode, on or off; unset, on where personal.json is.";
    LOCAL_PORT = "AMPUP_MEMORY_LOCAL_PORT": u16, positive(), None, unreadable None, "unset", "The local server's port; unset, personal.json's, else 8080.";
    CLIENT_UPDATE = "AMPUP_MEMORY_CLIENT_UPDATE": bool, SWITCH, Some(true), unreadable Some(false), "off", "Whether the client keeps itself current.";
    VERSION = "AMPUP_MEMORY_VERSION": String, TEXT, None, unreadable Some(String::new()), "a pinned release", "The release the installers install, which also stops the client updating itself.";
    CLIENT_REPO = "AMPUP_MEMORY_CLIENT_REPO": String, TEXT, None, unreadable None, "unset", "The repository client releases come from; unset, A79-ai/ampup-memory.";
    TELEMETRY_MANAGED = "AMPUP_MEMORY_TELEMETRY_MANAGED": bool, ONE, Some(false), unreadable Some(false), "0", "1 in managed settings: an administrator sends everyone's OpenTelemetry export, so nobody is asked.";
}

/// Says each of a person's settings whose value can't be read, once, on stderr.
pub(crate) fn say_unreadable() {
    for s in CLIENT_TABLE {
        if let Some(wrong) = s.wrong() {
            eprintln!("{}: {wrong}", crate::naming::BIN);
        }
    }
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
        "AMPUP_MEMORY_INDEX_METADATA_BYTES",
        Gone::Now("256 MiB, or 2.5% of the memory limit if that is less"),
    ),
    (
        "AMPUP_MEMORY_INDEX_CACHE_HOT",
        Gone::Now("half the index cache is kept for what is read again"),
    ),
    (
        "AMPUP_MEMORY_INDEX_FLAT_BYTES",
        Gone::Now("1 GiB, or a tenth of the memory limit if that is less"),
    ),
    (
        "AMPUP_MEMORY_INDEX_RESIDENT_BYTES",
        Gone::Now("1 GiB, or a tenth of the memory limit if that is less"),
    ),
    (
        "AMPUP_MEMORY_INDEX_TAIL_VECTORS_BYTES",
        Gone::Now("300 MB, or 2% of the memory limit if that is less"),
    ),
    ("AMPUP_MEMORY_INDEX_FACT_ROWS", Gone::Now("100,000 rows")),
    (
        "AMPUP_MEMORY_INDEX_FACT_ROWS_BYTES",
        Gone::Now("600 MB, or 3% of the memory limit if that is less"),
    ),
    ("AMPUP_MEMORY_INDEX_KEYED_ROWS", Gone::Now("200,000 rows")),
    (
        "AMPUP_MEMORY_INDEX_KEYED_ROWS_BYTES",
        Gone::Now("200 MB, or 2% of the memory limit if that is less"),
    ),
    (
        "AMPUP_MEMORY_INDEX_PASSAGE_ROWS_BYTES",
        Gone::Now(
            "2 KB for each of AMPUP_MEMORY_INDEX_PASSAGE_ROWS, or 3% of the memory limit if that is less",
        ),
    ),
    (
        "AMPUP_MEMORY_INDEX_PASSAGE_OCC_ROWS",
        Gone::Now("200,000 rows"),
    ),
    (
        "AMPUP_MEMORY_INDEX_PASSAGE_OCC_ROWS_BYTES",
        Gone::Now("100 MB, or 1% of the memory limit if that is less"),
    ),
    (
        "AMPUP_MEMORY_INDEX_RERANK_DIR",
        Gone::Now("the copies are under the temporary directory (TMPDIR)"),
    ),
    (
        "AMPUP_MEMORY_INDEX_RERANK_SWEEP_SECS",
        Gone::Now("every 600 s"),
    ),
    (
        "AMPUP_MEMORY_INDEX_REFINE",
        Gone::Now("AMPUP_MEMORY_INDEX_RERANK does it from local disk"),
    ),
    (
        "AMPUP_MEMORY_INDEX_NPROBES",
        Gone::Now("every partition is searched"),
    ),
    (
        "AMPUP_MEMORY_INDEX_PREWARM",
        Gone::Now("new index files are always loaded before searches use them"),
    ),
    (
        "AMPUP_MEMORY_INDEX_KEEP_VERSIONS_SECS",
        Gone::Now("a replaced index version is kept an hour"),
    ),
    ("AMPUP_MEMORY_INDEX_SERVE_HELD_SECS", Gone::Now("600 s")),
    ("AMPUP_MEMORY_INDEX_RETRIES", Gone::Now("5 more tries")),
    ("AMPUP_MEMORY_INDEX_STEP_ROWS", Gone::Now("250,000 rows")),
    ("AMPUP_MEMORY_INDEX_CHUNK_ROWS", Gone::Now("5,000 rows")),
    ("AMPUP_MEMORY_INDEX_MAX_FRAGMENTS", Gone::Now("32 files")),
    ("AMPUP_MEMORY_INDEX_MAX_DELTAS", Gone::Now("4 deltas")),
    (
        "AMPUP_MEMORY_INDEX_MAX_VECTOR_SEGMENTS",
        Gone::Now("2 segments"),
    ),
    (
        "AMPUP_MEMORY_INDEX_SPLIT_ROWS",
        Gone::Now("32,768 rows, or 16,384 in a compressed index"),
    ),
    (
        "AMPUP_MEMORY_INDEX_PASSAGE_KEYS_FIRST",
        Gone::Now("keys are read first, then occurrences and texts at once"),
    ),
    (
        "AMPUP_MEMORY_INDEX_PASSAGE_DEDUPE_BUDGET_SECS",
        Gone::Now("120 s"),
    ),
    (
        "AMPUP_MEMORY_INDEX_NOTES_PER_DAY",
        Gone::Now("a person may ask 500 times a day"),
    ),
    ("AMPUP_MEMORY_INDEX_MODEL", Gone::Now("give index --model")),
    (
        "AMPUP_MEMORY_RANK_GRAPH",
        Gone::Now("on, unless an org's or team's graph_ranking is off"),
    ),
    ("AMPUP_MEMORY_RANK_GRAPH_K", Gone::Now("1")),
    ("AMPUP_MEMORY_RANK_GRAPH_LIST", Gone::Now("60 hits")),
    ("AMPUP_MEMORY_RANK_GRAPH_FROM", Gone::Now("5 entities")),
    ("AMPUP_MEMORY_RANK_GRAPH_LINKS", Gone::Now("200 entities")),
    ("AMPUP_MEMORY_RANK_STEP_HEIGHT", Gone::Now("0.3")),
    ("AMPUP_MEMORY_RANK_STEP_STEEP", Gone::Now("0.5")),
    (
        "AMPUP_MEMORY_RANK_GROUP",
        Gone::Now("a hit brings at most 4 other facts"),
    ),
    (
        "AMPUP_MEMORY_RANK_GROUP_POOL",
        Gone::Now("a group takes any fact of its hit's entity"),
    ),
    (
        "AMPUP_MEMORY_RANK_RECENCY",
        Gone::Now("only an org's or team's classic_ranking scales by age"),
    ),
    (
        "AMPUP_MEMORY_RANK_WEAK_SIMILARITY",
        Gone::Now("set by the embedding model"),
    ),
    (
        "AMPUP_MEMORY_RANK_PHRASE",
        Gone::Now("phrases aren't searched for"),
    ),
    (
        "AMPUP_MEMORY_RANK_AND",
        Gone::Now("any of a query's words match"),
    ),
    (
        "AMPUP_MEMORY_RANK_KEYWORD_VECS_FROM_INDEX",
        Gone::Now("keyword hits are scored by the vector index"),
    ),
    (
        "AMPUP_MEMORY_RANK_DIGITS",
        Gone::Now("numbers in a query are searched for"),
    ),
    ("AMPUP_MEMORY_RANK_MAX_TERMS", Gone::Now("64 words")),
    ("AMPUP_MEMORY_RANK_TERM_ROWS", Gone::Now("1.5")),
    ("AMPUP_MEMORY_RANK_W_VALUE", Gone::Now("1")),
    ("AMPUP_MEMORY_RANK_W_SUBJECT", Gone::Now("0.6")),
    ("AMPUP_MEMORY_RANK_W_QUOTE", Gone::Now("0.5")),
    ("AMPUP_MEMORY_RANK_W_PRED", Gone::Now("0.2")),
    ("AMPUP_MEMORY_RANK_W_DATE", Gone::Now("0.2")),
    ("AMPUP_MEMORY_RANK_POOL", Gone::Now("300 rows")),
    ("AMPUP_MEMORY_RANK_SLOW_MS", Gone::Now("1,000 ms")),
    (
        "AMPUP_MEMORY_RANK_TIME",
        Gone::Now("the time a query names is ranked by, but not with classic_ranking"),
    ),
    (
        "AMPUP_MEMORY_RANK_TIME_WORDS",
        Gone::Now("a named time's year isn't searched for as a word"),
    ),
    (
        "AMPUP_MEMORY_RANK_TIME_MODE",
        Gone::Now("facts of the time a query names come first"),
    ),
    (
        "AMPUP_MEMORY_RANK_TIME_BOOST",
        Gone::Now("facts of the time a query names come first"),
    ),
    ("AMPUP_MEMORY_RANK_TIME_DAMP", Gone::Now("0.7")),
    ("AMPUP_MEMORY_RANK_ALPHA", Gone::Now("0.4")),
    (
        "AMPUP_MEMORY_RANK_RRF",
        Gone::Now("scores are fused by rank with graph_ranking or classic_ranking"),
    ),
    ("AMPUP_MEMORY_RANK_AGENT", Gone::Now("0.8")),
    ("AMPUP_MEMORY_RANK_COVER", Gone::Now("0.8")),
    (
        "AMPUP_MEMORY_RANK_DEDUP",
        Gone::Now("near-duplicates are shown once, but not with classic_ranking"),
    ),
    (
        "AMPUP_MEMORY_RANK_PASSAGE_TAIL_EPISODES",
        Gone::Now("2,000 episodes"),
    ),
    ("AMPUP_MEMORY_RANK_PASSAGE_TAIL_MB", Gone::Now("32 MB")),
    ("AMPUP_MEMORY_RANK_PASSAGE_TAIL_SECS", Gone::Now("10 s")),
    (
        "AMPUP_MEMORY_RANK_PASSAGE_PREFILTER_ROWS",
        Gone::Now("20,000 rows"),
    ),
    (
        "AMPUP_MEMORY_RANK_PASSAGE_PREFILTER_SHARE",
        Gone::Now("0.05"),
    ),
    (
        "AMPUP_MEMORY_RANK_PASSAGE_PREFILTER_MAX_ROWS",
        Gone::Now("100,000 rows"),
    ),
    (
        "AMPUP_MEMORY_RANK_PASSAGE_MAX_TERMS",
        Gone::Now("256 words"),
    ),
    (
        "AMPUP_MEMORY_RANK_PASSAGE_WIDEN_MIN_SHARE",
        Gone::Now("0.01"),
    ),
    (
        "AMPUP_MEMORY_RANK_PASSAGE_WIDEN_MAX_ROWS",
        Gone::Now("10,000 rows"),
    ),
    ("AMPUP_MEMORY_RANK_PASSAGE_SLOW_MS", Gone::Now("1,000 ms")),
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
    (
        "AMPUP_MEMORY_STEP_ADVICE_MAX_AGE_SECS",
        Gone::Now("a step's advice is dropped after 1,800 s"),
    ),
    (
        "AMPUP_MEMORY_MANAGED_SETTINGS",
        Gone::Now("Claude Code's own path for this system is read"),
    ),
    (
        "AMPUP_MEMORY_TAILSCALE",
        Gone::Now("the tailscale on the PATH is run, else the macOS app's"),
    ),
    (
        "AMPUP_MEMORY_AGENT_TARGET",
        Gone::Now("the engine runs on kubernetes"),
    ),
    (
        "AMPUP_MEMORY_AGENT_NAMESPACE",
        // Without it the agent would look after another namespace's engine, or none.
        Gone::Refused {
            restricts: |_| true,
            instead: "give the agent --namespace, or leave it out where the agent runs in the engine's own",
        },
    ),
    (
        "AMPUP_MEMORY_AGENT_POLL_SECONDS",
        Gone::Now("30 s, unless the agent is given --poll-seconds"),
    ),
    (
        "AMPUP_MEMORY_AGENT_SUPPORT_POLL_SECONDS",
        Gone::Now("5 s, unless the agent is given --support-poll-seconds"),
    ),
    (
        "AMPUP_MEMORY_AGENT_HEALTH_TIMEOUT_SECONDS",
        Gone::Now("120 s, unless the agent is given --health-timeout-seconds"),
    ),
    (
        "AMPUP_MEMORY_CONTROL_PLANE_URL",
        Gone::Now("give preflight --control-plane"),
    ),
    (
        "AMPUP_MEMORY_TRANSCRIBE_URL",
        // Recordings would go somewhere other than where this sent them.
        Gone::Refused {
            restricts: |v| v.trim_end_matches('/') != "https://api.elevenlabs.io",
            instead: "recordings go to https://api.elevenlabs.io alone: remove it, with AMPUP_MEMORY_TRANSCRIBE=off where they must not",
        },
    ),
    (
        "AMPUP_MEMORY_TRANSCRIBE_TOKENS_PER_MIN",
        Gone::Now("a minute of audio counts as 4,000 tokens"),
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
