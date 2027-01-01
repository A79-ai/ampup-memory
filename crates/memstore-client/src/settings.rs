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
use std::time::Duration;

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

/// A number of seconds, or none for `off`.
const SECS_OR_OFF: Kind<Option<u64>> = Kind {
    expected: "a number of seconds above 0, or off",
    parse: |v| match v.eq_ignore_ascii_case("off") {
        true => Some(None),
        false => v.parse().ok().filter(|n| *n > 0).map(Some),
    },
};

const SWITCH: Kind<bool> = Kind {
    expected: "on or off (or 1 or 0, true or false, yes or no)",
    parse: |v| match v.to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "yes" => Some(true),
        "off" | "0" | "false" | "no" => Some(false),
        _ => None,
    },
};

const SPAN: Kind<Duration> = Kind {
    expected: "a time like 7d, 24h, 90m or 30s, or a number of seconds",
    parse: span,
};

/// `24h`, `90m`, `45s`, `2d`, or a number of seconds.
pub fn span(s: &str) -> Option<Duration> {
    let s = s.trim();
    let (n, per) = match s.char_indices().last()? {
        (i, 'd') => (&s[..i], 86_400),
        (i, 'h') => (&s[..i], 3_600),
        (i, 'm') => (&s[..i], 60),
        (i, 's') => (&s[..i], 1),
        _ => (s, 1),
    };
    let n: u64 = n.trim().parse().ok()?;
    Some(Duration::from_secs(n.checked_mul(per)?))
}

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

/// `1`, and no other word for on: `true` never turned one of these on.
const ONE: Kind<bool> = Kind {
    expected: "1 or 0",
    parse: |v| match v {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    },
};

/// A share of something, from none to all of it.
const SHARE: Kind<f64> = Kind {
    expected: "a number from 0 to 1",
    parse: |v| v.parse().ok().filter(|n| (0.0..=1.0).contains(n)),
};

const TEAM_NOTES: Kind<&'static str> = Kind {
    expected: "learn or promote",
    parse: |v| match v.to_ascii_lowercase().as_str() {
        "learn" => Some("learn"),
        "promote" => Some("promote"),
        _ => None,
    },
};

const TRANSCRIBER: Kind<&'static str> = word("elevenlabs or off", |v| {
    ["elevenlabs", "off"]
        .into_iter()
        .find(|w| v.eq_ignore_ascii_case(w))
});

const PRUNING: Kind<&'static str> = Kind {
    expected: "on, dry-run or off",
    parse: |v| match v {
        "on" => Some("on"),
        "dry-run" => Some("dry-run"),
        "off" => Some("off"),
        _ => None,
    },
};

const SCHEDULER: Kind<&'static str> = Kind {
    expected: "internal or kubernetes",
    parse: |v| match v {
        "internal" => Some("internal"),
        "kubernetes" => Some("kubernetes"),
        _ => None,
    },
};

/// Days, 0 for `off`.
const DAYS_OR_OFF: Kind<u64> = Kind {
    expected: "a whole number of days, or off",
    parse: |v| match v {
        "off" => Some(0),
        v => v.parse().ok(),
    },
};

/// Whose models are called, in lower case.
const PROVIDER: Kind<&'static str> = Kind {
    expected: "openrouter, openrouter-batch, openai, ollama, anthropic, gemini, claude, codex, command, bedrock, \
               vertex, cortex or off",
    parse: |v| {
        const PROVIDERS: [&str; 13] = [
            "openrouter",
            "openrouter-batch",
            "openai",
            "ollama",
            "anthropic",
            "gemini",
            "claude",
            "codex",
            "command",
            "bedrock",
            "vertex",
            "cortex",
            "off",
        ];
        PROVIDERS.into_iter().find(|p| v.eq_ignore_ascii_case(p))
    },
};

/// Whether a role calls a model. A provider's name, which each role once took, reads as on: [`adopt_roles`] has
/// refused one that isn't every role's.
const ROLE_SWITCH: Kind<bool> = Kind {
    expected: "on or off",
    parse: |v| (SWITCH.parse)(v).or_else(|| (PROVIDER.parse)(v).map(|_| true)),
};

const EMBEDDER: Kind<&'static str> = word("local, openai, openrouter or off", |v| {
    ["local", "openai", "openrouter", "off"]
        .into_iter()
        .find(|w| v.eq_ignore_ascii_case(w))
});

const DECISIONS: Kind<&'static str> = Kind {
    expected: "openai, openrouter or off",
    parse: |v| {
        ["openai", "openrouter", "off"]
            .into_iter()
            .find(|p| v.eq_ignore_ascii_case(p))
    },
};

/// `required`, and no other word.
const REQUIRED: Kind<bool> = Kind {
    expected: "required",
    parse: |v| (v == "required").then_some(true),
};

/// On, or `off`: no other word stops what other servers rely on.
const LEASE: Kind<bool> = Kind {
    expected: "on or off",
    parse: |v| match v {
        "on" => Some(true),
        "off" => Some(false),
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
    /// Read with the spaces around it, not trimmed: a word that lets something go is that word alone, and a secret is
    /// every character of it.
    exact: bool,
}

impl<T: Clone> Setting<T> {
    /// Its value, none where it isn't set (or is blank). [`check`] has refused a value that doesn't parse before
    /// anything reads one, so here that is a panic, not a default taken in silence.
    pub fn given(&self) -> Option<T> {
        self.read().unwrap_or_else(|e| panic!("{e}"))
    }

    /// [`Setting::given`], and none where the value can't be read: for what a hook or a client reads too, which no
    /// [`check`] has gone before.
    pub fn readable(&self) -> Option<T> {
        self.read().ok().flatten()
    }

    /// Whether it is set, to nothing: where it says who is let in, a mistake rather than unset.
    pub fn blank(&self) -> bool {
        std::env::var_os(self.name).is_some_and(|v| v.to_string_lossy().trim().is_empty())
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
        if text.trim().is_empty() {
            return Ok(None);
        }
        let text = match self.exact {
            true => &*text,
            false => text.trim(),
        };
        let value = v.to_str().and_then(|_| (self.kind.parse)(text));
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

/// `NAME = "AMPUP_MEMORY_NAME": type, how it is read, its default, whether it is a secret (`plain`, `secret`, or
/// `exact` and `exact_secret`: [`Setting::exact`]), what it does;` a row.
macro_rules! settings {
    ($($id:ident = $name:literal: $t:ty, $kind:expr, $default:expr, $secret:ident, $doc:literal;)*) => {
        $(#[doc = $doc] pub static $id: Setting<$t> = Setting {
            name: $name,
            kind: $kind,
            default: $default,
            doc: $doc,
            secret: settings!(@ $secret).0,
            exact: settings!(@ $secret).1,
        };)*
        /// Every setting read here.
        pub static TABLE: &[&dyn Row] = &[$(&$id),*];
    };
    (@ plain) => { (false, false) };
    (@ secret) => { (true, false) };
    (@ exact) => { (false, true) };
    (@ exact_secret) => { (true, true) };
}

settings! {
    // Storage.
    PLATFORM = "AMPUP_MEMORY_PLATFORM": String, TEXT, None, plain, "The catalog: local, rest, gcp, aws, snowflake or databricks.";
    WAREHOUSE = "AMPUP_MEMORY_WAREHOUSE": String, TEXT, None, plain, "Where the rest and local catalogs keep tables; on aws, s3:// and S3_BUCKET unless set.";
    REST_URI = "AMPUP_MEMORY_REST_URI": String, TEXT, None, plain, "The rest catalog's address.";
    REST_PROPS = "AMPUP_MEMORY_REST_PROPS": String, TEXT, None, secret, "More properties of the rest catalog and its storage, key=value;key=value.";
    GLUE_DATABASE_PREFIX = "AMPUP_MEMORY_GLUE_DATABASE_PREFIX": String, TEXT, None, plain, "What each Glue database's name starts with, so installs can share one AWS account.";
    CLOUD_BIN = "AMPUP_MEMORY_CLOUD_BIN": String, TEXT, None, plain, "The cloud build a slim one runs in its place; unset, the release's, fetched once.";
    CLOUD_URL = "AMPUP_MEMORY_CLOUD_URL": String, TEXT, None, plain, "Where the cloud build is fetched from; unset, the release on GitHub.";
    // Maintenance.
    COMPACT = "AMPUP_MEMORY_COMPACT": bool, SWITCH, Some(true), plain, "Merge tables' small files, by night and by day; off stops every compaction.";
    COMPACT_MAX_FILES = "AMPUP_MEMORY_COMPACT_MAX_FILES": usize, at_least::<200>("a whole number, 200 or more"), Some(20_000), plain, "The most data files of a table the nightly window compacts.";
    COMPACT_MAX_BYTES = "AMPUP_MEMORY_COMPACT_MAX_BYTES": u64, whole(), Some(256 << 20), plain, "The most bytes of a table the nightly window compacts.";
    MAINTAIN_SECS = "AMPUP_MEMORY_MAINTAIN_SECS": u64, whole(), Some(600), plain, "How often old table snapshots are expired; 0 stops that, every compaction and the scheduled purge.";
    MAINTAIN_WINDOW = "AMPUP_MEMORY_MAINTAIN_WINDOW": String, TEXT, None, plain, "When the nightly rewrites run: HH:MM-HH:MM and a time zone, always or off.";
    PURGE_GRACE = "AMPUP_MEMORY_PURGE_GRACE": Duration, SPAN, Some(Duration::from_secs(7 * 86_400)), plain, "How long deleted or aged-out memory stays hidden before a scheduled purge erases it.";
    PURGE_FORGOTTEN = "AMPUP_MEMORY_PURGE_FORGOTTEN": bool, SWITCH, Some(false), plain, "Whether a purge also erases the text of what people forgot themselves.";
    DELETE_UNNAMED_FILES = "AMPUP_MEMORY_DELETE_UNNAMED_FILES": bool, SWITCH, Some(false), plain, "Whether the nightly window deletes files older than 7 days that no table names.";
    PURGE_TEAM_LEFTOVERS = "AMPUP_MEMORY_PURGE_TEAM_LEFTOVERS": bool, SWITCH, Some(false), plain, "Whether the nightly window deletes what is under a purged team's name with no purge of it recorded as under way.";
    // Server.
    MAX_STALENESS_MS = "AMPUP_MEMORY_MAX_STALENESS_MS": u64, whole(), Some(1000), plain, "How stale a cached read may be before a background refresh, in milliseconds.";
    CATALOG_REFRESH_SECS = "AMPUP_MEMORY_CATALOG_REFRESH_SECS": u64, whole(), Some(300), plain, "How often the catalog connection is rebuilt for fresh tokens.";
    STORAGE_REQUESTS = "AMPUP_MEMORY_STORAGE_REQUESTS": usize, positive(), Some(64), plain, "Object-store requests in flight per process.";
    MEMORY_BYTES = "AMPUP_MEMORY_MEMORY_BYTES": u64, whole(), None, plain, "The memory the process may use; unset, its container's limit.";
    BACKGROUND_CATALOG_READS_PER_MIN = "AMPUP_MEMORY_BACKGROUND_CATALOG_READS_PER_MIN": f64, NUMBER, Some(0.0), plain, "Catalog loads background work may make a minute; 0 for no limit.";
    HEAP_PROFILE_SECS = "AMPUP_MEMORY_HEAP_PROFILE_SECS": u64, whole(), Some(0), plain, "How often the heap's largest allocation sites are logged; 0 never.";
    ROLE = "AMPUP_MEMORY_ROLE": String, TEXT, None, plain, "What this server does: all (the default), serve or worker.";
    CELL = "AMPUP_MEMORY_CELL": String, TEXT, None, plain, "This server's cell; unset, the default one.";
    CELL_MAP = "AMPUP_MEMORY_CELL_MAP": String, TEXT, None, plain, "Which cell holds which org, a JSON object.";
    CELL_URLS = "AMPUP_MEMORY_CELL_URLS": String, TEXT, None, plain, "Where the default cell reaches the others, a JSON object.";
    METRICS_PORT = "AMPUP_MEMORY_METRICS_PORT": u16, whole(), None, plain, "Serve /metrics on this port to anyone who reaches it; unset, on the public port to the admin key.";
    CONSOLE_URL = "AMPUP_MEMORY_CONSOLE_URL": String, TEXT, None, plain, "The console that links in mail and in the doctor's report open.";
    EXPLORER_URL = "AMPUP_MEMORY_EXPLORER_URL": String, TEXT, None, plain, "Where the weekly digest's links go, {org} standing for the org; unset, it has none.";
    MCP_TOOLS = "AMPUP_MEMORY_MCP_TOOLS": String, TEXT, None, plain, "The tools /mcp lists: all, or names; unset, a short list.";
    RATE_LIMIT = "AMPUP_MEMORY_RATE_LIMIT": String, TEXT, None, plain, "Requests each key and person may make, like 60/min:120; ingest keys ten times that; off lifts the hooks' own limit too.";
    HEADER_TIMEOUT_SECS = "AMPUP_MEMORY_HEADER_TIMEOUT_SECS": Option<u64>, SECS_OR_OFF, Some(Some(660)), plain, "How long a connection may take to send a request's headers, idle ones too.";
    STUDIO_PRELOAD = "AMPUP_MEMORY_STUDIO_PRELOAD": bool, SWITCH, Some(true), plain, "Load what Studio and searches read ahead of the requests for it; off loads it as it is asked for.";
    WARM_SKIP = "AMPUP_MEMORY_WARM_SKIP": String, TEXT, None, plain, "Orgs the start never warms: names, a trailing * matching any ending.";
    AUDIT_SINK = "AMPUP_MEMORY_AUDIT_SINK": String, TEXT, None, plain, "Where audit events are copied: stdout, file:<path> or an https URL.";
    AUDIT_SINK_TOKEN = "AMPUP_MEMORY_AUDIT_SINK_TOKEN": String, TEXT, None, secret, "The bearer token sent to an https audit sink.";
    MAX_EPISODES = "AMPUP_MEMORY_MAX_EPISODES": u64, positive(), None, plain, "The most episodes this deployment holds, across every org and team; unset, no cap.";
    LOG_FILE = "AMPUP_MEMORY_LOG_FILE": String, TEXT, None, plain, "The file the process writes its output to, capped; unset, stdout and stderr.";
    LOG_USER_IDS = "AMPUP_MEMORY_LOG_USER_IDS": bool, SWITCH, Some(false), plain, "Log full user and admin IDs instead of masked labels (for debugging).";
    // What the deployment tells its control plane, and what model calls are traced to.
    DEPLOYMENT_CREDENTIAL = "AMPUP_MEMORY_DEPLOYMENT_CREDENTIAL": String, TEXT, None, plain, "The file enrolling the deployment wrote, by which it reports to its control plane; unset, it reports nothing.";
    TELEMETRY = "AMPUP_MEMORY_TELEMETRY": bool, SWITCH, Some(true), plain, "Report counts and conditions to the control plane, where there is a deployment credential.";
    TELEMETRY_MIRROR = "AMPUP_MEMORY_TELEMETRY_MIRROR": String, TEXT, None, plain, "A copy of each report sent, with the spool beside it; unset, telemetry.jsonl beside the credential.";
    TELEMETRY_INTERVAL_SECS = "AMPUP_MEMORY_TELEMETRY_INTERVAL_SECS": u64, whole(), Some(60), plain, "How often the deployment reports its state; 5 at least.";
    TELEMETRY_INVENTORY_SECS = "AMPUP_MEMORY_TELEMETRY_INVENTORY_SECS": u64, whole(), Some(3600), plain, "How often what it holds is counted for a report; 60 at least.";
    PRICES = "AMPUP_MEMORY_PRICES": bool, SWITCH, Some(true), plain, "Read model list prices once a day from OpenRouter's public list; off uses the built-in ones.";
    BYOK = "AMPUP_MEMORY_BYOK": bool, SWITCH, Some(false), plain, "Count model tokens and answers as on the customer's own model key.";
    TRACE_ORGS = "AMPUP_MEMORY_TRACE_ORGS": String, TEXT, None, plain, "The orgs whose model calls are traced, comma-separated, where a trace endpoint is set; unset, every org's.";
    // Who is let in, and as whom.
    CALLER_IDENTITY = "AMPUP_MEMORY_CALLER_IDENTITY": String, TEXT, None, plain, "How callers are told apart: token, google, snowflake or fixed, or several in the order tried; unset, every caller is one.";
    DIRECTORY = "AMPUP_MEMORY_DIRECTORY": bool, REQUIRED, Some(false), exact, "required: only the directory lets callers in, each into an org they select.";
    SERVE_ANY_SCOPE = "AMPUP_MEMORY_SERVE_ANY_SCOPE": bool, ONE, Some(false), exact, "1: a request may name any scope, on a server that identifies no one and listens on this machine alone.";
    API_KEYS = "AMPUP_MEMORY_API_KEYS": String, TEXT, None, plain, "The keys file: admin keys, and a single-scope server's own.";
    SUPER_ADMINS = "AMPUP_MEMORY_SUPER_ADMINS": String, TEXT, None, plain, "Emails, comma-separated, whose sign-in through the Auth0 tenant is an admin of every org; unset, nobody's.";
    DISABLED_FILE = "AMPUP_MEMORY_DISABLED_FILE": String, TEXT, None, plain, "A server's own list of disabled users.";
    TEAM_CSV = "AMPUP_MEMORY_TEAM_CSV": String, TEXT, None, plain, "A server's own team csv.";
    ALLOWED_ORIGINS = "AMPUP_MEMORY_ALLOWED_ORIGINS": String, TEXT, None, plain, "Browser origins that may call the server, comma-separated; unset, none.";
    SECRET_KEY = "AMPUP_MEMORY_SECRET_KEY": String, TEXT, None, secret, "32 bytes, base64 or hex, that seal identity providers' secrets and directory snapshots; the same on every server.";
    JWT_SECRET = "AMPUP_MEMORY_JWT_SECRET": String, TEXT, None, exact_secret, "The secret callers' tokens are signed with, 32 characters or more.";
    JWT_PUBLIC_KEY = "AMPUP_MEMORY_JWT_PUBLIC_KEY": String, TEXT, None, plain, "The public key callers' tokens are signed with, as PEM.";
    JWT_JWKS_URL = "AMPUP_MEMORY_JWT_JWKS_URL": String, TEXT, None, plain, "Where the issuer of callers' tokens publishes its keys.";
    JWT_ISSUER = "AMPUP_MEMORY_JWT_ISSUER": String, TEXT, None, plain, "The issuer callers' tokens must name.";
    JWT_AUDIENCE = "AMPUP_MEMORY_JWT_AUDIENCE": String, TEXT, None, plain, "The audience callers' tokens must name.";
    JWT_ORG_CLAIM = "AMPUP_MEMORY_JWT_ORG_CLAIM": String, TEXT, None, exact, "The claim that must name AMPUP_MEMORY_ORG, or none for an issuer without one; unset, org.";
    JWT_GROUPS_CLAIM = "AMPUP_MEMORY_JWT_GROUPS_CLAIM": String, TEXT, None, plain, "The claim that holds a caller's groups; unset, groups.";
    JWT_USER_CLAIMS = "AMPUP_MEMORY_JWT_USER_CLAIMS": String, TEXT, None, plain, "The claims that may name the caller, in the order tried; unset, email,sub.";
    OIDC_ISSUER = "AMPUP_MEMORY_OIDC_ISSUER": String, TEXT, None, plain, "The identity provider people sign in through.";
    OIDC_AUDIENCE = "AMPUP_MEMORY_OIDC_AUDIENCE": String, TEXT, None, plain, "The client ids that provider's tokens may be for, comma-separated.";
    OIDC_CLI_CLIENT_ID = "AMPUP_MEMORY_OIDC_CLI_CLIENT_ID": String, TEXT, None, plain, "The client id the command line signs in with; unset, the first of AMPUP_MEMORY_OIDC_AUDIENCE.";
    OIDC_CLI_CLIENT_SECRET = "AMPUP_MEMORY_OIDC_CLI_CLIENT_SECRET": String, TEXT, None, exact_secret, "A public client's secret, served to every client that asks how to sign in.";
    OIDC_CLI_CALLBACK_PORT = "AMPUP_MEMORY_OIDC_CLI_CALLBACK_PORT": u16, positive(), None, plain, "The loopback port that client has registered; unset, any free one.";
    OIDC_CLIENT_SECRET = "AMPUP_MEMORY_OIDC_CLIENT_SECRET": String, TEXT, None, exact_secret, "auth login's --client-secret.";
    AUTH0_ISSUER = "AMPUP_MEMORY_AUTH0_ISSUER": String, TEXT, None, plain, "The platform's Auth0 tenant.";
    AUTH0_CLIENT_IDS = "AMPUP_MEMORY_AUTH0_CLIENT_IDS": String, TEXT, None, plain, "The client ids that tenant's tokens may be for, comma-separated.";
    AUTH0_OPERATORS_ORG = "AMPUP_MEMORY_AUTH0_OPERATORS_ORG": String, TEXT, None, plain, "The Auth0 organization whose members operate the server; unset, none does.";
    AUTH0_CLI_CLIENT_ID = "AMPUP_MEMORY_AUTH0_CLI_CLIENT_ID": String, TEXT, None, plain, "The client id the command line signs in with there; unset, the first of AMPUP_MEMORY_AUTH0_CLIENT_IDS.";
    AUTH0_CLI_CALLBACK_PORT = "AMPUP_MEMORY_AUTH0_CLI_CALLBACK_PORT": u16, positive(), None, plain, "The loopback port that client has registered; unset, any free one.";
    SIGNUP_URL = "AMPUP_MEMORY_SIGNUP_URL": String, TEXT, None, plain, "A sign-up service beside the server, https or on this machine; unset, no sign-up is offered.";
    ALLOW_LOCAL_ISSUERS = "AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS": bool, ONE, Some(false), exact, "1: an org's identity provider may be on this machine, over http too (development).";
    PRIVATE_ISSUER_HOSTS = "AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS": String, TEXT, None, plain, "Hosts in one's own network an org's identity provider may be on: host[:port], or org=host[:port].";
    PRIVATE_ISSUER_CA = "AMPUP_MEMORY_PRIVATE_ISSUER_CA": String, TEXT, None, plain, "A PEM file of the CA those hosts' certificates chain to.";
    IAP_AUDIENCE = "AMPUP_MEMORY_IAP_AUDIENCE": String, TEXT, None, plain, "The audience Google's Identity-Aware Proxy mints for this service; unset, no proxy.";
    ID_AUDIENCE = "AMPUP_MEMORY_ID_AUDIENCE": String, TEXT, None, plain, "The addresses a Google ID token may be for, comma-separated, beside those the service learns are its own.";
    BIGQUERY_CALLER = "AMPUP_MEMORY_BIGQUERY_CALLER": String, TEXT, None, plain, "The one Google identity, by its numeric id, that may say which user it asks for: BigQuery's.";
    WHOAMI_FUNCTION = "AMPUP_MEMORY_WHOAMI_FUNCTION": String, TEXT, None, plain, "The BigQuery function the server learns that identity through.";
    INBOX_TABLE = "AMPUP_MEMORY_INBOX_TABLE": String, TEXT, None, plain, "The BigQuery table remember_memory writes to on Google Cloud; unset, it is not offered there.";
    FN_PORT = "AMPUP_MEMORY_FN_PORT": u16, positive(), None, plain, "The port the Snowflake app's service functions call.";
    FN_SECRET = "AMPUP_MEMORY_FN_SECRET": String, TEXT, None, exact_secret, "What proves a call there comes from the app's own functions, 16 characters or more.";
    // Where it listens, and which server writes.
    SERVE_BIND = "AMPUP_MEMORY_SERVE_BIND": String, TEXT, None, plain, "The address it listens on; unset, this machine alone (127.0.0.1).";
    PUBLIC_URL = "AMPUP_MEMORY_PUBLIC_URL": String, TEXT, None, plain, "The URL callers reach the server at, which sign-in needs past this machine.";
    WRITER_LEASE = "AMPUP_MEMORY_WRITER_LEASE": bool, LEASE, Some(true), exact, "off: write without the lease that keeps one server writing, for a catalog no other server shares.";
    WRITER_LEASE_IDENTITY_BUCKET = "AMPUP_MEMORY_WRITER_LEASE_IDENTITY_BUCKET": String, TEXT, None, plain, "The one bucket the server may reach with its own cloud identity to keep that lease; unset, none.";
    // Administering a local server.
    ADMIN_KEY = "AMPUP_MEMORY_ADMIN_KEY": String, TEXT, None, secret, "A server's admin key: what a local server's first start makes its own from, and what the client signs in with.";
    ADMIN_URL = "AMPUP_MEMORY_ADMIN_URL": String, TEXT, None, plain, "The server `ampup-memory-client admin` administers, with AMPUP_MEMORY_ADMIN_KEY; unset, the one saved by admin login.";
    ADMIN_ALLOW_HTTP = "AMPUP_MEMORY_ADMIN_ALLOW_HTTP": bool, SWITCH, Some(false), plain, "Let the client send AMPUP_MEMORY_ADMIN_KEY to another machine over plain http.";
    // Models.
    LLM = "AMPUP_MEMORY_LLM": &'static str, PROVIDER, None, plain, "Whose models every role calls, or off; unset, OpenRouter's where there is an OPENROUTER_API_KEY.";
    LLM_MODEL = "AMPUP_MEMORY_LLM_MODEL": String, TEXT, None, plain, "The one model every role calls; unset, the provider's small one, and its strong one to learn and compile.";
    LLM_URL = "AMPUP_MEMORY_LLM_URL": String, TEXT, None, plain, "The address models are called at; unset, the provider's own. Alone, it means openai at that address.";
    LLM_KEY = "AMPUP_MEMORY_LLM_KEY": String, TEXT, None, secret, "The key the models' address is sent; unset, the provider's own variable, for the provider's own address alone.";
    LLM_KEY_FILE = "AMPUP_MEMORY_LLM_KEY_FILE": String, TEXT, None, plain, "A file holding AMPUP_MEMORY_LLM_KEY.";
    LLM_REGION = "AMPUP_MEMORY_LLM_REGION": String, TEXT, None, plain, "The region models run in on bedrock (unset, AWS_REGION, else us-east-1) and vertex (unset, global).";
    LLM_COMMAND = "AMPUP_MEMORY_LLM_COMMAND": String, TEXT, None, plain, "What command runs for each call; unset, claude or codex, whichever is installed. Alone, it means command.";
    LLM_CONTEXT = "AMPUP_MEMORY_LLM_CONTEXT": u32, positive(), Some(32_768), plain, "The context Ollama loads a model with, in tokens.";
    EXTRACT = "AMPUP_MEMORY_EXTRACT": &'static str, PROVIDER, None, plain, "AMPUP_MEMORY_LLM by its first name, which installs in the field carry: with it, facts are judged by a decisions model alone.";
    EXTRACT_MODEL = "AMPUP_MEMORY_EXTRACT_MODEL": String, TEXT, None, plain, "The model that extracts, shares, compiles, dreams and replays, as installs in the field name it.";
    ADVICE_MODEL = "AMPUP_MEMORY_ADVICE_MODEL": String, TEXT, None, plain, "The model that learns advice and compiles skills; unset, AMPUP_MEMORY_LLM_MODEL, else the provider's strong one.";
    ADVICE = "AMPUP_MEMORY_ADVICE": bool, ROLE_SWITCH, Some(true), plain, "Learn advice; off also stops judging, unless AMPUP_MEMORY_JUDGE is on.";
    ADVICE_ROUTE = "AMPUP_MEMORY_ADVICE_ROUTE": bool, ROLE_SWITCH, Some(true), plain, "Route get_advice, keep what people say and fold profiles.";
    COMPILE = "AMPUP_MEMORY_COMPILE": bool, ROLE_SWITCH, Some(true), plain, "Compile skills from documents.";
    DREAM = "AMPUP_MEMORY_DREAM": bool, ROLE_SWITCH, Some(true), plain, "Dream, on a schedule or asked for.";
    JUDGE = "AMPUP_MEMORY_JUDGE": bool, ROLE_SWITCH, None, plain, "Judge sessions and runs; unset, as AMPUP_MEMORY_ADVICE.";
    GRADE = "AMPUP_MEMORY_GRADE": bool, ROLE_SWITCH, Some(true), plain, "Grade requests with the chat model; off, with the decisions model.";
    ANSWER = "AMPUP_MEMORY_ANSWER": &'static str, PROVIDER, None, plain, "Whose model answers ask_memory; unset or off, none does.";
    ANSWER_MODEL = "AMPUP_MEMORY_ANSWER_MODEL": String, TEXT, None, plain, "The model that answers ask_memory; alone, a Gemini model on Vertex AI.";
    DECIDE = "AMPUP_MEMORY_DECIDE": &'static str, DECISIONS, None, plain, "Whose decisions model is asked, or off; unset, the one on the route models take.";
    DECIDE_MODEL = "AMPUP_MEMORY_DECIDE_MODEL": String, TEXT, None, plain, "The decisions model.";
    DECIDE_URL = "AMPUP_MEMORY_DECIDE_URL": String, TEXT, None, plain, "The address the decisions model is asked at; unset, its vendor's own.";
    DECIDE_KEY = "AMPUP_MEMORY_DECIDE_KEY": String, TEXT, None, secret, "The key the decisions model's address is sent; unset, its vendor's variable, for the vendor's own address alone.";
    LLM_PARALLEL = "AMPUP_MEMORY_LLM_PARALLEL": usize, positive(), Some(2), plain, "Runs of a model's CLI at once, across every role.";
    EXTRACT_PARALLEL = "AMPUP_MEMORY_EXTRACT_PARALLEL": usize, positive(), Some(8), plain, "Extraction requests in flight at once.";
    MODEL_TIMEOUT_SECS = "AMPUP_MEMORY_MODEL_TIMEOUT_SECS": u64, whole(), Some(600), plain, "The longest one model request or CLI run may take, reply included.";
    EXTRACT_GOAL_BLIND = "AMPUP_MEMORY_EXTRACT_GOAL_BLIND": bool, SWITCH, None, plain, "Read every scope's episodes for facts, or none; unset, each scope's extract setting says.";
    EXTRACT_SESSIONS = "AMPUP_MEMORY_EXTRACT_SESSIONS": bool, SWITCH, Some(true), plain, "Read the record of each session that ended in the last week for facts, once.";
    EXTRACT_THINKING = "AMPUP_MEMORY_EXTRACT_THINKING": bool, SWITCH, Some(true), plain, "Let Claude models think before they answer.";
    EXTRACT_JUDGE = "AMPUP_MEMORY_EXTRACT_JUDGE": bool, SWITCH, Some(true), plain, "Have a decisions model drop the extracted facts not worth keeping.";
    CALL_BATCH = "AMPUP_MEMORY_CALL_BATCH": bool, SWITCH, Some(true), plain, "Read recorded calls through the model API's batches, where it has them.";
    MODEL_CACHE = "AMPUP_MEMORY_MODEL_CACHE": String, TEXT, None, plain, "Where model replies are kept: a directory, gs://…, s3://… or off; unset, nowhere on a hosted server.";
    // Embeddings and search.
    EMBED = "AMPUP_MEMORY_EMBED": &'static str, EMBEDDER, None, plain, "Whose model embeds text: local, openai, openrouter or off; unset, by the keys there are.";
    EMBED_MODEL = "AMPUP_MEMORY_EMBED_MODEL": String, TEXT, None, plain, "The embedding model; unset, the provider's usual one.";
    EMBED_DIMS = "AMPUP_MEMORY_EMBED_DIMS": i32, positive(), None, plain, "The embedding model's width; unset, what the engine knows of it.";
    EMBED_URL = "AMPUP_MEMORY_EMBED_URL": String, TEXT, None, plain, "The address of the embeddings API; unset, the provider's own.";
    EMBED_KEY = "AMPUP_MEMORY_EMBED_KEY": String, TEXT, None, secret, "The embeddings API's key; unset, the provider's own variable.";
    EMBED_KEY_FILE = "AMPUP_MEMORY_EMBED_KEY_FILE": String, TEXT, None, plain, "A file holding AMPUP_MEMORY_EMBED_KEY.";
    EMBED_CACHE = "AMPUP_MEMORY_EMBED_CACHE": String, TEXT, None, plain, "Where computed vectors are kept: a directory, gs://…, s3://… or off; unset, nowhere on a hosted server.";
    MODEL_DIR = "AMPUP_MEMORY_MODEL_DIR": String, TEXT, None, plain, "Where local embedding models are kept; unset, ~/.cache/memstore/models.";
    EMBED_QUERY_TIMEOUT_MS = "AMPUP_MEMORY_EMBED_QUERY_TIMEOUT_MS": u64, whole(), Some(1500), plain, "How long one try at embedding a search's query through an API may take.";
    EMBED_INPUT_BYTES = "AMPUP_MEMORY_EMBED_INPUT_BYTES": usize, at_least::<MIN_EMBED_INPUT_BYTES>("a whole number, 3000 or more"), None, plain, "The most bytes one embedding input holds before it is cut; unset, by the model's own limit.";
    INDEX_URI = "AMPUP_MEMORY_INDEX_URI": String, TEXT, None, plain, "Where search indexes live: a path, gs://… or s3://…; unset, ~/.cache/memstore/index.";
    INDEX_CACHE_BYTES = "AMPUP_MEMORY_INDEX_CACHE_BYTES": usize, whole(), None, plain, "Memory for search index files; unset, 1 GiB or a tenth of the memory limit if that is less.";
    INDEX_RQ_BITS = "AMPUP_MEMORY_INDEX_RQ_BITS": usize, whole(), Some(0), plain, "Bits a dimension of a compressed vector index; 0 builds the uncompressed kind.";
    INDEX_RERANK = "AMPUP_MEMORY_INDEX_RERANK": usize, whole(), Some(0), plain, "Times the rows a vector search wants that it scores again exactly, from a copy on local disk; 0 none.";
    INDEX_PASSAGE_ROWS = "AMPUP_MEMORY_INDEX_PASSAGE_ROWS": usize, whole(), Some(50_000), plain, "Passage rows kept in memory.";
    PASSAGE_DEDUPE = "AMPUP_MEMORY_PASSAGE_DEDUPE": &'static str, DEDUPE, Some("off"), plain, "The passage index that holds each text once: on, off, or build (kept up to date but not read).";
    CHUNKING = "AMPUP_MEMORY_CHUNKING": bool, CHUNK_SWITCH, Some(false), plain, "Index episodes in chunks (deprecated); off, the default, each whole.";
    FRESHNESS = "AMPUP_MEMORY_FRESHNESS": bool, SWITCH, Some(false), plain, "Mark facts that have gone stale as reads serve them, where no org or team says.";
    FRESHNESS_MARKS = "AMPUP_MEMORY_FRESHNESS_MARKS": String, TEXT, None, plain, "Which marks reads give, of later, overdue and stale; unset, later and overdue.";
    CONFLICTS = "AMPUP_MEMORY_CONFLICTS": bool, SWITCH, Some(false), plain, "Record facts that disagree and mark them as reads serve them, where no org or team says.";
    // Advice and sessions.
    ADVICE_SECS = "AMPUP_MEMORY_ADVICE_SECS": u64, whole(), Some(600), plain, "How often the server learns advice; 0 never.";
    ADVICE_MIN_NEW = "AMPUP_MEMORY_ADVICE_MIN_NEW": u64, whole(), Some(10), plain, "New rewarded runs before a learn.";
    ADVICE_PERSONAL_MAX = "AMPUP_MEMORY_ADVICE_PERSONAL_MAX": usize, whole(), None, plain, "People whose own advice one round learns; 0 none, unset everyone.";
    ADVICE_PERSONAL_RUNS = "AMPUP_MEMORY_ADVICE_PERSONAL_RUNS": usize, whole(), None, plain, "Rewarded runs a person's own advice waits for where no org or team says; unset or 0, the server's usual bars.";
    ADVICE_NOTE_MIN_NEW = "AMPUP_MEMORY_ADVICE_NOTE_MIN_NEW": usize, positive(), Some(5), plain, "New runs a note waits for before it is rewritten.";
    ADVICE_BACKED_RUNS = "AMPUP_MEMORY_ADVICE_BACKED_RUNS": usize, positive(), Some(2), plain, "Runs an outcome or a person rewarded that are enough for a note.";
    ADVICE_TRIALS = "AMPUP_MEMORY_ADVICE_TRIALS": bool, SWITCH, Some(true), plain, "Try a note's rewrite against the note before it replaces it.";
    ADVICE_TEAM = "AMPUP_MEMORY_ADVICE_TEAM": &'static str, TEAM_NOTES, Some("learn"), plain, "Where team notes come from: learn, from runs; promote, once a night from people's own notes.";
    ADVICE_EVIDENCE = "AMPUP_MEMORY_ADVICE_EVIDENCE": usize, whole(), Some(3), plain, "People a note must have helped to be reported ratified, where no org or team says.";
    ADVICE_HOLDOUT = "AMPUP_MEMORY_ADVICE_HOLDOUT": f64, SHARE, Some(0.0), plain, "The share of new sessions handed nothing memory holds, where no org or team says.";
    ADVICE_JUDGE = "AMPUP_MEMORY_ADVICE_JUDGE": bool, SWITCH, Some(true), plain, "Have models read unrewarded runs and sessions; off, only sessions that were routed advice are judged.";
    ADVICE_JUDGE_AFTER_SECS = "AMPUP_MEMORY_ADVICE_JUDGE_AFTER_SECS": u32, whole(), Some(1800), plain, "How old an unrewarded run is before it is judged.";
    ADVICE_JUDGE_MAX = "AMPUP_MEMORY_ADVICE_JUDGE_MAX": usize, whole(), Some(50), plain, "The most runs judged in a round.";
    PUBLIC_CAPABILITIES = "AMPUP_MEMORY_PUBLIC_CAPABILITIES": bool, SWITCH, Some(true), plain, "Suggest public skills and MCP servers with advice.";
    AUTO_REVIEW_EVERY = "AMPUP_MEMORY_AUTO_REVIEW_EVERY": u64, positive(), Some(30), plain, "How often the server looks for proposed changes to decide, in seconds.";
    CONTEXT_REVIEW_SECS = "AMPUP_MEMORY_CONTEXT_REVIEW_SECS": u64, whole(), Some(3600), plain, "How often scopes due a review of their context are looked for; 0 never.";
    SESSION_JUDGE_WAIT_SECS = "AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS": u64, whole(), Some(600), plain, "How long after a session's last step it is judged.";
    SESSION_SWEEP_SECS = "AMPUP_MEMORY_SESSION_SWEEP_SECS": u64, whole(), Some(60), plain, "How often idle sessions are ended and ended ones judged.";
    SESSION_FLUSH_SECS = "AMPUP_MEMORY_SESSION_FLUSH_SECS": u64, positive(), Some(60), plain, "How often held session rows are committed.";
    SESSION_ENDS_AT_ONCE = "AMPUP_MEMORY_SESSION_ENDS_AT_ONCE": usize, positive(), Some(4), plain, "Session ends read at once; the rest are asked to come back.";
    SESSIONS_PER_DAY = "AMPUP_MEMORY_SESSIONS_PER_DAY": usize, whole(), Some(10_000), plain, "Sessions one person may start in a scope in a day.";
    RUNS_PER_DAY = "AMPUP_MEMORY_RUNS_PER_DAY": usize, whole(), Some(10_000), plain, "Runs one person may record in a scope in a day.";
    LOG_PER_DAY = "AMPUP_MEMORY_LOG_PER_DAY": usize, whole(), Some(50_000), plain, "Answers, runs, ratings and rewards one person may log in a scope in a day.";
    // Skills compiled from documents.
    COMPILE_SOURCES = "AMPUP_MEMORY_COMPILE_SOURCES": String, TEXT, None, plain, "Source prefixes skills are compiled from, comma-separated or *, where no org or team says.";
    COMPILE_BATCH = "AMPUP_MEMORY_COMPILE_BATCH": usize, positive(), Some(12), plain, "Sources a compile round reads, where no org or team says.";
    COMPILE_BATCH_CHARS = "AMPUP_MEMORY_COMPILE_BATCH_CHARS": usize, positive(), Some(60_000), plain, "Characters of sources a compile round reads.";
    COMPILE_MAX_TOKENS = "AMPUP_MEMORY_COMPILE_MAX_TOKENS": u32, positive(), Some(16_000), plain, "The longest reply a library update may write.";
    COMPILE_PARALLEL = "AMPUP_MEMORY_COMPILE_PARALLEL": usize, positive(), Some(4), plain, "Skill graphs compiled at once.";
    AIP_MODEL = "AMPUP_MEMORY_AIP_MODEL": String, TEXT, None, plain, "The model skill graphs are compiled with, where no org or team says; unset, the compile model.";
    // Dreaming and pruning.
    DREAM_ON = "AMPUP_MEMORY_DREAM_ON": String, TEXT, None, plain, "The scopes that are dreamed over, comma-separated; unset, none.";
    DREAM_RULES = "AMPUP_MEMORY_DREAM_RULES": bool, SWITCH, Some(true), plain, "Tidy the team's standing rules each night on every scope, where the dream is off: merge rewordings, rewrite garbled ones, end the older of two that conflict.";
    DREAM_NOTES = "AMPUP_MEMORY_DREAM_NOTES": bool, SWITCH, Some(true), plain, "Check people's own notes and the team's task notes each night: suggest to each person what to merge, end or rewrite in their own notes, and take out of a task note an item said twice or against a standing rule.";
    DREAM_FACTS = "AMPUP_MEMORY_DREAM_FACTS": usize, positive(), Some(20), plain, "New facts of its own an audience waits for before a pass.";
    DREAM_CALLS_PER_DAY = "AMPUP_MEMORY_DREAM_CALLS_PER_DAY": usize, positive(), Some(2_000), plain, "Model calls a scope's passes may make in a day.";
    DREAM_WAIT_DAYS = "AMPUP_MEMORY_DREAM_WAIT_DAYS": u64, DAYS_OR_OFF, Some(7), plain, "Days an unsure decision waits for a person before it applies; 0 or off, forever.";
    DREAM_SCHEDULER = "AMPUP_MEMORY_DREAM_SCHEDULER": &'static str, SCHEDULER, Some("internal"), plain, "What starts passes: internal, this server; kubernetes, a CronJob.";
    DREAM_JOB_TEMPLATE = "AMPUP_MEMORY_DREAM_JOB_TEMPLATE": String, TEXT, None, plain, "The pod template file dreams are launched from as Kubernetes Jobs.";
    DREAM_SCHEDULE_TICK = "AMPUP_MEMORY_DREAM_SCHEDULE_TICK": String, TEXT, None, plain, "What names a scheduled pass, so the CronJob's retry isn't a second one: dream-schedule's --tick.";
    PRUNE = "AMPUP_MEMORY_PRUNE": &'static str, PRUNING, Some("on"), plain, "Retire stored text its replacement holds whole: on, dry-run (plan and log) or off.";
    // Recordings.
    TRANSCRIBE = "AMPUP_MEMORY_TRANSCRIBE": &'static str, TRANSCRIBER, Some("off"), plain, "The service that transcribes recordings added in Studio: elevenlabs, with ELEVENLABS_API_KEY, or off.";
    TRANSCRIBE_TIMEOUT_SECS = "AMPUP_MEMORY_TRANSCRIBE_TIMEOUT_SECS": u64, whole(), Some(120), plain, "How long transcribing a recording added in one request may take; at least 5.";
    // Sources, and other services.
    GITHUB_API = "AMPUP_MEMORY_GITHUB_API": String, TEXT, None, plain, "GitHub's API, for a GitHub Enterprise server; unset, https://api.github.com.";
    GITHUB_RAW = "AMPUP_MEMORY_GITHUB_RAW": String, TEXT, None, plain, "Where a public repository's files are read; unset, https://raw.githubusercontent.com.";
    GITHUB_REVIEW_BOT = "AMPUP_MEMORY_GITHUB_REVIEW_BOT": String, TEXT, None, plain, "How a review bot that posts from a person's account opens its reviews, so they count as a bot's.";
    SLACK_API = "AMPUP_MEMORY_SLACK_API": String, TEXT, None, plain, "Slack's API; unset, https://slack.com.";
    SENTRY_URL = "AMPUP_MEMORY_SENTRY_URL": String, TEXT, None, plain, "Sentry's address, after SENTRY_URL; unset, sentry-cli's, else https://sentry.io.";
    SENTRY_TOKEN_FILE = "AMPUP_MEMORY_SENTRY_TOKEN_FILE": String, TEXT, None, plain, "A file holding the Sentry token, where SENTRY_AUTH_TOKEN is unset.";
    MAIL_FROM = "AMPUP_MEMORY_MAIL_FROM": String, TEXT, None, plain, "Who mail is from, like AmpUp Memory <memory@example.com>; unset, none is sent.";
    MAIL_URL = "AMPUP_MEMORY_MAIL_URL": String, TEXT, None, plain, "Where the mail provider's requests go; unset, to the provider.";
    WRAPPED_HUBSPOT = "AMPUP_MEMORY_WRAPPED_HUBSPOT": String, TEXT, None, plain, "The HubSpot form Wrapped's email addresses go to, <portal>/<form>; unset, the log alone.";
    // Jobs and measurements run by hand.
    BACKFILL_REDO = "AMPUP_MEMORY_BACKFILL_REDO": String, TEXT, None, plain, "backfill-quotes' --redo: recompute the quotes there are.";
    DATASETS = "AMPUP_MEMORY_DATASETS": String, TEXT, None, plain, "Where eval datasets are kept, gs://bucket/prefix.";
    EVAL_GROUPS = "AMPUP_MEMORY_EVAL_GROUPS": String, TEXT, None, plain, "The groups search-batch's searches run in, comma-separated; unset, none.";
    // The deployment agent. Its command line reads these (`env =` in AgentArgs), and says what is wrong with one.
    AGENT_STATE = "AMPUP_MEMORY_AGENT_STATE": String, TEXT, None, plain, "Where the agent keeps its state.";
    AGENT_CREDENTIAL_SECRET = "AMPUP_MEMORY_AGENT_CREDENTIAL_SECRET": String, TEXT, None, plain, "The Kubernetes Secret the credential is mounted from.";
    AGENT_TOFU = "AMPUP_MEMORY_AGENT_TOFU": String, TEXT, None, plain, "Trust the control plane's key on first use where none is pinned.";
    AGENT_IMAGE_REPOSITORY = "AMPUP_MEMORY_AGENT_IMAGE_REPOSITORY": String, TEXT, None, plain, "The only repository the engine may run from.";
    AGENT_EMBED_PROVIDERS = "AMPUP_MEMORY_AGENT_EMBED_PROVIDERS": String, TEXT, None, plain, "The embeddings backends the control plane may choose.";
    AGENT_DRIFT_MODE = "AMPUP_MEMORY_AGENT_DRIFT_MODE": String, TEXT, None, plain, "Report workload drift, or repair it.";
    AGENT_NAMESPACE = "AMPUP_MEMORY_AGENT_NAMESPACE": String, TEXT, None, plain, "The engine's namespace; unset, the agent's own.";
    AGENT_DEPLOYMENT = "AMPUP_MEMORY_AGENT_DEPLOYMENT": String, TEXT, None, plain, "The engine's Deployment.";
    AGENT_CONTAINER = "AMPUP_MEMORY_AGENT_CONTAINER": String, TEXT, None, plain, "The engine's container.";
    AGENT_ALSO_DEPLOYMENTS = "AMPUP_MEMORY_AGENT_ALSO_DEPLOYMENTS": String, TEXT, None, plain, "More Deployments given the engine's version and flags.";
    AGENT_KUBE_API = "AMPUP_MEMORY_AGENT_KUBE_API": String, TEXT, None, plain, "A Kubernetes API other than the in-cluster one, for tests.";
    AGENT_HEALTH_URL = "AMPUP_MEMORY_AGENT_HEALTH_URL": String, TEXT, None, plain, "The engine's health address.";
    AGENT_HEALTH_TOKEN_FILE = "AMPUP_MEMORY_AGENT_HEALTH_TOKEN_FILE": String, TEXT, None, plain, "A file with an admin key for the health address.";
    AGENT_ENGINE_URL = "AMPUP_MEMORY_AGENT_ENGINE_URL": String, TEXT, None, plain, "The engine's address, for support diagnostics.";
    AGENT_ADMIN_KEY_FILE = "AMPUP_MEMORY_AGENT_ADMIN_KEY_FILE": String, TEXT, None, plain, "A file with the engine's admin key, for support diagnostics.";
    AGENT_ROLLOUT_TIMEOUT_SECONDS = "AMPUP_MEMORY_AGENT_ROLLOUT_TIMEOUT_SECONDS": String, TEXT, None, plain, "Seconds a rollout may take before it is rolled back.";
    AGENT_HEALTH_TIMEOUT_SECONDS = "AMPUP_MEMORY_AGENT_HEALTH_TIMEOUT_SECONDS": String, TEXT, None, plain, "Seconds the engine may take to be healthy after a rollout before it is rolled back.";
    AGENT_COSIGN_KEY = "AMPUP_MEMORY_AGENT_COSIGN_KEY": String, TEXT, None, plain, "The public key images must be signed with.";
    AGENT_ALLOW_UNSIGNED = "AMPUP_MEMORY_AGENT_ALLOW_UNSIGNED": String, TEXT, None, plain, "Apply images with no signature check where no key is pinned.";
    AGENT_REGISTRY_AUTH = "AMPUP_MEMORY_AGENT_REGISTRY_AUTH": String, TEXT, None, plain, "How signatures are read from the registry.";
    AGENT_REGISTRY_URL = "AMPUP_MEMORY_AGENT_REGISTRY_URL": String, TEXT, None, plain, "A registry API other than the repository's host, for tests.";
    AGENT_SIGNATURE_REPOSITORY = "AMPUP_MEMORY_AGENT_SIGNATURE_REPOSITORY": String, TEXT, None, plain, "The repository the images' signatures are in.";
    CONTROL_PLANE_KEY = "AMPUP_MEMORY_CONTROL_PLANE_KEY": String, TEXT, None, plain, "The control plane's public key, where the credential doesn't pin it.";
    // Memory of what users say.
    KEEP = "AMPUP_MEMORY_KEEP": bool, SWITCH, Some(true), plain, "Keep the preferences and decisions people state, and share what enough of them said.";
    AGGREGATE_SECS = "AMPUP_MEMORY_AGGREGATE_SECS": u64, positive(), Some(3600), plain, "How often what enough people said is shared in a scope.";
    DIGEST = "AMPUP_MEMORY_DIGEST": bool, SWITCH, Some(false), plain, "Send the weekly digest by mail.";
    TRAIN_LOG = "AMPUP_MEMORY_TRAIN_LOG": String, TEXT, None, plain, "Where the model calls of orgs that turned train_log on are kept whole; unset or off, nowhere.";
    PROFILE = "AMPUP_MEMORY_PROFILE": bool, SWITCH, Some(false), plain, "Fold each person's notes into a profile where no org or team says.";
    TRANSCRIPTS = "AMPUP_MEMORY_TRANSCRIPTS": bool, SWITCH, Some(true), plain, "Keep coding-agent sessions' whole transcripts where no org or team says.";
    APPEND_TURNS = "AMPUP_MEMORY_APPEND_TURNS": bool, SWITCH, Some(false), plain, "Take the messages apps append to a person's sessions: for trying out.";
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

/// A row as in [`TABLE`], with what a value that can't be read is taken as.
macro_rules! client_settings {
    ($($id:ident = $name:literal: $t:ty, $kind:expr, $default:expr, $secret:ident, unreadable $un:expr, $taken:literal, $doc:literal;)*) => {
        $(#[doc = $doc] pub static $id: ClientSetting<$t> = ClientSetting {
            setting: Setting { name: $name, kind: $kind, default: $default, doc: $doc, secret: settings!(@ $secret).0, exact: settings!(@ $secret).1 },
            unreadable: $un,
            taken_as: $taken,
        };)*
        /// Every setting of a person's machine read here. [`check`] leaves them out: a server started from an agent's
        /// environment has them in its own.
        static CLIENT_TABLE: &[&dyn Row] = &[$(&$id),*];
    };
}

client_settings! {
    URL = "AMPUP_MEMORY_URL": String, TEXT, None, plain, unreadable None, "unset", "The team's server; unset, the one signed in to.";
    ORG = "AMPUP_MEMORY_ORG": String, TEXT, None, plain, unreadable None, "unset", "The org there; unset, the sign-in's.";
    TEAM = "AMPUP_MEMORY_TEAM": String, TEXT, None, plain, unreadable None, "unset", "The team there; unset, the sign-in's.";
    SCOPE = "AMPUP_MEMORY_SCOPE": String, TEXT, None, plain, unreadable None, "unset", "mine keeps what this machine sends in the person's own memory.";
    TOKEN = "AMPUP_MEMORY_TOKEN": String, TEXT, None, secret, unreadable None, "unset", "The token sent to AMPUP_MEMORY_URL, in place of a sign-in.";
    API_KEY = "AMPUP_MEMORY_API_KEY": String, TEXT, None, secret, unreadable None, "unset", "A personal API key to sign in with, in place of a browser.";
    LOGIN_PORT = "AMPUP_MEMORY_LOGIN_PORT": u16, positive(), None, plain, unreadable None, "unset", "The loopback port browser sign-in comes back to; unset, the one the server names, else any free one.";
    CONTEXT = "AMPUP_MEMORY_CONTEXT": String, TEXT, None, plain, unreadable None, "unset", "The saved context to use, in place of the current one.";
    CONFIG_DIR = "AMPUP_MEMORY_CONFIG_DIR": String, TEXT, None, plain, unreadable None, "unset", "Where contexts and sign-ins are kept; unset, ~/.ampup-memory.";
    INSTALL_DIR = "AMPUP_MEMORY_INSTALL_DIR": String, TEXT, None, plain, unreadable None, "unset", "Where the installers put the binaries; unset, ~/.local/bin.";
    HOOKS = "AMPUP_MEMORY_HOOKS": bool, HOOKS_SWITCH, Some(true), plain, unreadable Some(false), "off", "Whether the hooks do anything at all.";
    CAPTURE = "AMPUP_MEMORY_CAPTURE": bool, SWITCH, Some(true), plain, unreadable Some(false), "off", "Whether sessions are remembered.";
    USAGE = "AMPUP_MEMORY_USAGE": bool, SWITCH, Some(true), plain, unreadable Some(false), "off", "Whether totals of what the coding agents here used are sent, where the org takes them.";
    STARTER = "AMPUP_MEMORY_STARTER": bool, SWITCH, Some(true), plain, unreadable Some(false), "off", "Whether CLAUDE.md, AGENTS.md and rules files are imported.";
    TASK_CUTS = "AMPUP_MEMORY_TASK_CUTS": bool, SWITCH, Some(true), plain, unreadable Some(false), "off", "Whether a conversation is cut into one session per task, which sends its earlier messages with each new one.";
    SPLIT = "AMPUP_MEMORY_SPLIT": &'static str, SPLITS, None, plain, unreadable Some("test"), "test", "For an eval harness: test sessions read advice and teach nothing; train ones teach.";
    RECALL = "AMPUP_MEMORY_RECALL": &'static str, RECALLS, Some("first"), plain, unreadable None, "first", "Which prompts of a session recall facts: first or every.";
    QUICK_RATE = "AMPUP_MEMORY_QUICK_RATE": &'static str, RATE, Some("on"), plain, unreadable Some("off"), "off", "Whether a bare + or - rates the session (off: it goes to the agent) and whether Stop says so (quiet: not).";
    AUTOANSWER = "AMPUP_MEMORY_AUTOANSWER": &'static str, ANSWERS, None, plain, unreadable Some("off"), "off", "Whether the memory answers in the person's place: on, shadow or off; unset, the saved choice, else shadow.";
    AUTOANSWER_AWAY = "AMPUP_MEMORY_AUTOANSWER_AWAY": Option<u64>, MINUTES_OR_OFF, None, plain, unreadable Some(None), "off", "Minutes without a reply before Claude goes ahead with what it offered, or off; unset, the saved choice, else 10.";
    TEAM_SKILLS = "AMPUP_MEMORY_TEAM_SKILLS": bool, SWITCH, Some(true), plain, unreadable Some(false), "off", "Whether the team's skills are written into Claude Code's skills folder.";
    AIDER = "AMPUP_MEMORY_AIDER": String, TEXT, None, plain, unreadable None, "unset", "The command that runs Aider; unset, aider.";
    AUTOSTART = "AMPUP_MEMORY_AUTOSTART": bool, SWITCH, Some(true), plain, unreadable Some(false), "off", "Whether a session's start may start the local server.";
    PERSONAL = "AMPUP_MEMORY_PERSONAL": bool, SWITCH, None, plain, unreadable None, "unset", "Personal mode, on or off; unset, on where personal.json is.";
    LOCAL_PORT = "AMPUP_MEMORY_LOCAL_PORT": u16, positive(), None, plain, unreadable None, "unset", "The local server's port; unset, personal.json's, else 8080.";
    CLIENT_UPDATE = "AMPUP_MEMORY_CLIENT_UPDATE": bool, SWITCH, Some(true), plain, unreadable Some(false), "off", "Whether the client keeps itself current.";
    PLUGIN_UPDATE = "AMPUP_MEMORY_PLUGIN_UPDATE": bool, SWITCH, Some(true), plain, unreadable Some(false), "off", "Whether the client keeps the Claude Code plugin current.";
    VERSION = "AMPUP_MEMORY_VERSION": String, TEXT, None, plain, unreadable Some(String::new()), "a pinned release", "The release the installers install, which also stops the client updating itself.";
    CLIENT_REPO = "AMPUP_MEMORY_CLIENT_REPO": String, TEXT, None, plain, unreadable None, "unset", "The repository client releases come from; unset, A79-ai/ampup-memory.";
    TELEMETRY_MANAGED = "AMPUP_MEMORY_TELEMETRY_MANAGED": bool, ONE, Some(false), plain, unreadable Some(false), "0", "1 in managed settings: an administrator sends everyone's OpenTelemetry export, so nobody is asked.";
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
/// ([`Gone::Refused`]), or a role's own model settings would send its calls somewhere else than before
/// ([`adopt_roles`]): one error naming every such setting. The engine calls it first in `main`, before anything reads
/// a setting; a client or a hook, which calls no model, never says a word of those.
pub fn check() -> Result<(), String> {
    let mut wrong: Vec<String> = TABLE.iter().filter_map(|s| s.wrong()).collect();
    wrong.extend(found().refused.iter().cloned());
    let mut roles = Found::default();
    adopt_roles(&mut roles);
    for n in &roles.notes {
        eprintln!("{}: {n}", crate::naming::BIN);
    }
    wrong.extend(roles.refused);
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
    /// A number that is fixed at `now`, but whose old value `off` turned something off, as setting `into` to off does:
    /// honoured as [`Gone::Merged`] is.
    Fixed {
        now: &'static str,
        off: &'static str,
        into: &'static str,
    },
    /// It kept something from happening, which ignoring it would let happen: refused where `restricts` says of its
    /// value that it did, and then `instead` says what to set. Any other value is only said to be gone.
    Refused {
        restricts: fn(&str) -> bool,
        instead: &'static str,
    },
}

/// A switch of one kind of compaction, which `AMPUP_MEMORY_COMPACT` took over.
const COMPACTION: Gone = Gone::Merged {
    into: "AMPUP_MEMORY_COMPACT",
    value: |v| (v == "off").then(|| "off".to_string()),
};

/// How often one kind of compaction ran, where 0 was never.
const fn compacted(now: &'static str) -> Gone {
    Gone::Fixed {
        now,
        off: "0",
        into: "AMPUP_MEMORY_COMPACT",
    }
}

/// A number of work done ahead of the requests for it, where 0 was none of it.
const fn preloaded(now: &'static str) -> Gone {
    Gone::Fixed {
        now,
        off: "0",
        into: "AMPUP_MEMORY_STUDIO_PRELOAD",
    }
}

/// The settings taken away, by their new names (their `MEMSTORE_` spellings are read as those by then). A row goes in
/// with the change that stops reading the setting, never before: until then it still works. A name that is in neither
/// table is never mentioned: other programs' variables share the prefix.
static REMOVED: &[(&str, Gone)] = &[
    (
        "AMPUP_MEMORY_JWT_REQUIRE_VERIFIED_EMAIL",
        Gone::Now("a token that says its email isn't verified is refused"),
    ),
    (
        "AMPUP_MEMORY_IAP_JWKS_URL",
        Gone::Now("the keys Google publishes"),
    ),
    (
        "AMPUP_MEMORY_IAP_KEYS_TTL_SECS",
        Gone::Refused {
            restricts: |v| !v.parse::<u64>().is_ok_and(|s| s >= 3_600),
            instead: "the proxy's keys are read again every hour, and at once for a key not held: unset it",
        },
    ),
    (
        "AMPUP_MEMORY_ANSWER_AT",
        Gone::Refused {
            restricts: |v| v.parse::<f64>().is_ok_and(|p| p > 0.85 && p <= 1.0),
            instead: "a question is answered for a person where the model is 0.85 sure and a note of theirs settles it: to have none answered, set AMPUP_MEMORY_DECIDE=off here or AMPUP_MEMORY_AUTOANSWER=off on the person's machine",
        },
    ),
    ("AMPUP_MEMORY_BATCH_GATHER_SECS", Gone::Now("5 s")),
    (
        "AMPUP_MEMORY_BATCH_MAX_REQUESTS",
        Gone::Now("5,000 requests a batch"),
    ),
    ("AMPUP_MEMORY_BATCH_MAX_MB", Gone::Now("100 MB a batch")),
    (
        "AMPUP_MEMORY_CALL_SETTLE_MINUTES",
        Gone::Now("a recorded call is read once unchanged for 30 minutes"),
    ),
    ("AMPUP_MEMORY_EXTRACT_SECS", Gone::Now("every 5 s")),
    (
        "AMPUP_MEMORY_EXTRACT_WHAT_HAPPENED",
        Gone::Now("a text's facts are read, not an account of it whole"),
    ),
    (
        "AMPUP_MEMORY_EXTRACT_PRICE",
        Gone::Now("give backfill --price"),
    ),
    (
        "AMPUP_MEMORY_EMBED_DELAY_MS",
        Gone::Now("a query is embedded at once"),
    ),
    (
        "AMPUP_MEMORY_CHUNK_BYTES",
        Gone::Now("1,500 bytes, with AMPUP_MEMORY_CHUNKING=on"),
    ),
    (
        "AMPUP_MEMORY_CHUNK_OVERLAP",
        Gone::Now("150 bytes, with AMPUP_MEMORY_CHUNKING=on"),
    ),
    (
        "AMPUP_MEMORY_ORT_URL",
        // The download would go to a host this kept it from.
        Gone::Refused {
            restricts: |v| {
                !v.starts_with("https://github.com/microsoft/onnxruntime/releases/download/")
            },
            instead: "ONNX Runtime is fetched from GitHub alone: put the library on this machine and name it in ORT_DYLIB_PATH, and nothing is fetched",
        },
    ),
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
        "AMPUP_MEMORY_HARD_STALENESS_MS",
        Gone::Refused {
            restricts: |v| v.parse::<u64>().is_ok_and(|ms| ms < 60_000),
            instead: "a read waits for fresh rows once its own are 6 times AMPUP_MEMORY_MAX_STALENESS_MS old, a minute at least, and can't be told to sooner: remove it",
        },
    ),
    (
        "AMPUP_MEMORY_CATALOG_FRESH_SECS",
        Gone::Now("a catalog is opened again after 45 minutes, or before its token runs out"),
    ),
    (
        "AMPUP_MEMORY_TABLE_UPDATES_PER_10S",
        Gone::Now("it is 4 on gcp, no limit elsewhere"),
    ),
    ("AMPUP_MEMORY_BODY_TTL_MS", Gone::Now("it is 60000")),
    (
        "AMPUP_MEMORY_DIRECTORY_LAG_MS",
        Gone::Now("it is 5000, or AMPUP_MEMORY_MAX_STALENESS_MS if that is more"),
    ),
    (
        "AMPUP_MEMORY_DIRECTORY_SNAPSHOT_EVERY",
        Gone::Now("it is 500"),
    ),
    ("AMPUP_MEMORY_VIS_REFRESH_MS", Gone::Now("it is 5000")),
    ("AMPUP_MEMORY_VIS_FULL_EVERY_SECS", Gone::Now("it is 600")),
    ("AMPUP_MEMORY_SLOW_VISIBILITY_MS", Gone::Now("it is 200")),
    (
        "AMPUP_MEMORY_CACHE_BYTES",
        Gone::Now(
            "it is 3 GiB, or a quarter of the memory limit (AMPUP_MEMORY_MEMORY_BYTES) if that is less",
        ),
    ),
    (
        "AMPUP_MEMORY_DECODED_FACTS_BYTES",
        Gone::Now(
            "it is 2 GiB, or 15% of the memory limit (AMPUP_MEMORY_MEMORY_BYTES) if that is less",
        ),
    ),
    (
        "AMPUP_MEMORY_SOURCES_INDEX_BYTES",
        Gone::Now(
            "it is 64 MiB, or 1% of the memory limit (AMPUP_MEMORY_MEMORY_BYTES) if that is less",
        ),
    ),
    (
        "AMPUP_MEMORY_WRITE_BUDGET_BYTES",
        Gone::Now(
            "it is 5% of the memory limit (AMPUP_MEMORY_MEMORY_BYTES), 256 MiB at least; 1 GiB with no limit",
        ),
    ),
    ("AMPUP_MEMORY_VIEW_FACTS", Gone::Now("it is 200000")),
    ("AMPUP_MEMORY_WHOLE_LISTINGS", Gone::Now("it is 3")),
    ("AMPUP_MEMORY_SQL_METRIC_MB", Gone::Now("it is 512")),
    ("AMPUP_MEMORY_SQL_METRIC_SECS", Gone::Now("it is 30")),
    ("AMPUP_MEMORY_BACKGROUND_YIELD_MS", Gone::Now("it is 1500")),
    ("AMPUP_MEMORY_BACKGROUND_LOADS", Gone::Now("it is 4")),
    ("AMPUP_MEMORY_BACKGROUND_HEAVY", Gone::Now("it is 1")),
    (
        "AMPUP_MEMORY_BACKGROUND_COMMIT_WAIT_MS",
        Gone::Now("it is 10000"),
    ),
    (
        "AMPUP_MEMORY_MAINTAIN_KEEP",
        Gone::Now("it is 10 snapshots of each table; ampup-memory maintain takes another number"),
    ),
    ("AMPUP_MEMORY_MAINTAIN_GRACE_SECS", Gone::Now("it is 120")),
    ("AMPUP_MEMORY_MAINTAIN_PACE", Gone::Now("it is 2s")),
    (
        "AMPUP_MEMORY_MAINTAIN_BUDGET",
        Gone::Now("a night's work ends as AMPUP_MEMORY_MAINTAIN_WINDOW closes"),
    ),
    ("AMPUP_MEMORY_DREAM_BUDGET", Gone::Now("it is 10m a scope")),
    ("AMPUP_MEMORY_COMPACT_FILES", Gone::Now("it is 200")),
    (
        "AMPUP_MEMORY_COMPACT_EVERY",
        Gone::Now("by the number of files alone"),
    ),
    ("AMPUP_MEMORY_LEDGER_COMPACT", COMPACTION),
    ("AMPUP_MEMORY_LEDGER_COMPACT_FILES", Gone::Now("it is 500")),
    ("AMPUP_MEMORY_LEDGER_COMPACT_EVERY", Gone::Now("it is 24h")),
    (
        "AMPUP_MEMORY_LEDGER_COMPACT_MAX_FILES",
        Gone::Now("it is 100000"),
    ),
    (
        "AMPUP_MEMORY_LEDGER_COMPACT_MAX_BYTES",
        Gone::Now("it is 256 MiB"),
    ),
    (
        "AMPUP_MEMORY_LEDGER_TAIL_SECS",
        compacted("it is every 600 s"),
    ),
    ("AMPUP_MEMORY_LEDGER_TAIL_FILES", Gone::Now("it is 100")),
    (
        "AMPUP_MEMORY_LEDGER_TAIL_BASE_BYTES",
        Gone::Now("it is 1 MiB"),
    ),
    (
        "AMPUP_MEMORY_FACTS_TAIL_SECS",
        compacted("it is every 900 s"),
    ),
    ("AMPUP_MEMORY_FACTS_TAIL_FILES", Gone::Now("it is 100")),
    (
        "AMPUP_MEMORY_FACTS_TAIL_BASE_BYTES",
        Gone::Now("it is 1 MiB"),
    ),
    ("AMPUP_MEMORY_DIRECTORY_COMPACT", COMPACTION),
    (
        "AMPUP_MEMORY_DIRECTORY_COMPACT_SECS",
        compacted("it is every 60 s"),
    ),
    (
        "AMPUP_MEMORY_DIRECTORY_COMPACT_FILES",
        Gone::Now("it is 100"),
    ),
    (
        "AMPUP_MEMORY_DIRECTORY_COMPACT_EVERY",
        Gone::Now("by the number of files alone"),
    ),
    (
        "AMPUP_MEMORY_DIRECTORY_COMPACT_MAX_FILES",
        Gone::Now("it is 20000"),
    ),
    (
        "AMPUP_MEMORY_DIRECTORY_COMPACT_MAX_BYTES",
        Gone::Now("it is 256 MiB"),
    ),
    ("AMPUP_MEMORY_DAY_COMPACT", COMPACTION),
    (
        "AMPUP_MEMORY_DAY_COMPACT_SECS",
        compacted("it is every 900 s"),
    ),
    ("AMPUP_MEMORY_DAY_COMPACT_FIRST_SECS", Gone::Now("it is 90")),
    ("AMPUP_MEMORY_DAY_COMPACT_FILES", Gone::Now("it is 200")),
    (
        "AMPUP_MEMORY_DAY_COMPACT_EVERY",
        Gone::Now("by the number of files alone"),
    ),
    (
        "AMPUP_MEMORY_DAY_COMPACT_MAX_FILES",
        Gone::Now("it is 20000"),
    ),
    (
        "AMPUP_MEMORY_DAY_COMPACT_MAX_BYTES",
        Gone::Now("it is 64 MiB"),
    ),
    (
        "AMPUP_MEMORY_DAY_COMPACT_TABLES",
        Gone::Fixed {
            now: "extractions, aggregate_requests and feedback",
            off: "none",
            into: "AMPUP_MEMORY_COMPACT",
        },
    ),
    (
        "AMPUP_MEMORY_SERVE_WORKSPACES",
        Gone::Now("start it with serve --workspaces"),
    ),
    (
        "AMPUP_MEMORY_KEYED_PORT",
        Gone::Now("start it with serve --keyed-port PORT"),
    ),
    (
        "AMPUP_MEMORY_LOCAL_INDEX_URI",
        Gone::Now("a local store's index is in its own directory"),
    ),
    (
        "AMPUP_MEMORY_DEPLOYMENT_ID",
        Gone::Now("it is the id in AMPUP_MEMORY_DEPLOYMENT_CREDENTIAL"),
    ),
    (
        "AMPUP_MEMORY_INGEST_RATE_LIMIT",
        Gone::Refused {
            restricts: |v| !v.eq_ignore_ascii_case("off"),
            instead: "ingest keys get ten times AMPUP_MEMORY_RATE_LIMIT: set that, and remove this",
        },
    ),
    (
        "AMPUP_MEMORY_HOOK_START_RATE",
        Gone::Now("it is 6/min:20, and AMPUP_MEMORY_RATE_LIMIT=off lifts it"),
    ),
    ("AMPUP_MEMORY_MAX_CONNECTIONS", Gone::Now("it is 4096")),
    ("AMPUP_MEMORY_MAX_IN_FLIGHT", Gone::Now("it is 1024")),
    (
        "AMPUP_MEMORY_MAX_IN_FLIGHT_PER_CALLER",
        Gone::Now("it is 64"),
    ),
    (
        "AMPUP_MEMORY_MAX_SEARCHES",
        Gone::Now("it is the CPUs this server may use, at least 2"),
    ),
    (
        "AMPUP_MEMORY_MAX_HOOKS",
        Gone::Now("it is two for each CPU this server may use, at least 4"),
    ),
    ("AMPUP_MEMORY_MAX_BLOCKING_THREADS", Gone::Now("it is 512")),
    ("AMPUP_MEMORY_CELL_MAX_READS", Gone::Now("it is 64")),
    ("AMPUP_MEMORY_CELL_READ_TIMEOUT_SECS", Gone::Now("it is 45")),
    ("AMPUP_MEMORY_EXTRACT_SCOPES", Gone::Now("it is 4")),
    ("AMPUP_MEMORY_MEMORY_LOG_SECS", Gone::Now("it is 30")),
    ("AMPUP_MEMORY_JUMP_MB", Gone::Now("it is 1024")),
    ("AMPUP_MEMORY_STALL_MS", Gone::Now("it is 1000")),
    (
        "AMPUP_MEMORY_STALL_STACKS",
        Gone::Now("a stall's log line always has them"),
    ),
    ("AMPUP_MEMORY_SHED_HIGH_PERCENT", Gone::Now("it is 85")),
    ("AMPUP_MEMORY_SHED_LOW_PERCENT", Gone::Now("it is 75")),
    ("AMPUP_MEMORY_SLOW_REQUEST_MS", Gone::Now("it is 1000")),
    (
        "AMPUP_MEMORY_SHUTDOWN_DRAIN_SECS",
        Gone::Now("it is 5, and 0 on a loopback port"),
    ),
    ("AMPUP_MEMORY_SHUTDOWN_WAIT_SECS", Gone::Now("it is 60")),
    ("AMPUP_MEMORY_READY_TIMEOUT_SECS", Gone::Now("it is 300")),
    ("AMPUP_MEMORY_WARM_DAYS", Gone::Now("it is 7")),
    ("AMPUP_MEMORY_WARM_CONCURRENCY", Gone::Now("it is 1")),
    ("AMPUP_MEMORY_WARM_GRACE_SECS", Gone::Now("it is 300")),
    (
        "AMPUP_MEMORY_STUDIO_PRELOAD_DELAY_SECS",
        Gone::Now("it is 90"),
    ),
    ("AMPUP_MEMORY_PRIME_SECS", Gone::Now("it is 60")),
    ("AMPUP_MEMORY_KEEP_WARM_IDLE_SECS", Gone::Now("it is 1800")),
    (
        "AMPUP_MEMORY_KEEP_WARM_FULL_CACHE",
        Gone::Now("a scope's search isn't warmed while the index cache is full"),
    ),
    ("AMPUP_MEMORY_HOME_AHEAD_SECS", Gone::Now("it is 60")),
    ("AMPUP_MEMORY_HOME_WATCHED_SECS", Gone::Now("it is 1800")),
    ("AMPUP_MEMORY_HOME_IDLE_RENEW_SECS", Gone::Now("it is 2400")),
    ("AMPUP_MEMORY_HOME_KEEP_WARM_SECS", Gone::Now("it is 300")),
    ("AMPUP_MEMORY_HOME_READERS_SECS", Gone::Now("it is 60")),
    (
        "AMPUP_MEMORY_PIN_TTL",
        Gone::Now("it is 3600; a request may ask for its own"),
    ),
    ("AMPUP_MEMORY_PIN_MAX_TTL", Gone::Now("it is 86400")),
    ("AMPUP_MEMORY_PIN_MAX_AGE", Gone::Now("it is 7 days")),
    ("AMPUP_MEMORY_KEEP_WARM_SECS", preloaded("it is every 20 s")),
    ("AMPUP_MEMORY_PRIME_AT_ONCE", preloaded("it is 1")),
    (
        "AMPUP_MEMORY_READS_AHEAD_SECS",
        preloaded("it is every 240 s"),
    ),
    (
        "AMPUP_MEMORY_HELD_DAYS",
        Gone::Refused {
            restricts: |v| v.parse::<f64>().is_ok_and(|d| d < 14.0),
            instead: "a held write waits 14 days for approval and can't be told to go sooner: remove it",
        },
    ),
    ("AMPUP_MEMORY_HELD_MAX", Gone::Now("it is 200")),
    ("AMPUP_MEMORY_AUDIT_FLUSH_SECS", Gone::Now("it is 60")),
    ("AMPUP_MEMORY_ALERTS_EVAL_SECS", Gone::Now("it is 60")),
    (
        "AMPUP_MEMORY_USAGE_PERSIST_SECS",
        Gone::Now("it is 60, and 30 in a dream's own job"),
    ),
    (
        "AMPUP_MEMORY_TRACE_INGESTS",
        Gone::Now("exports are stored as they come"),
    ),
    ("AMPUP_MEMORY_TRACE_BEHIND", Gone::Now("it is 32")),
    ("AMPUP_MEMORY_TRACE_ANSWER_MS", Gone::Now("it is 4000")),
    ("AMPUP_MEMORY_TRACE_ALERTS_SECS", Gone::Now("it is 300")),
    ("AMPUP_MEMORY_TRAIN_LOG_FOLLOW_SECS", Gone::Now("it is 30")),
    ("AMPUP_MEMORY_TRAIN_LOG_SWEEP_SECS", Gone::Now("it is 3600")),
    ("AMPUP_MEMORY_LENS_SECS", Gone::Now("it is 120")),
    ("AMPUP_MEMORY_LENS_EPISODES", Gone::Now("it is 50")),
    ("AMPUP_MEMORY_AGENT_BUDGET_SECS", Gone::Now("it is 45")),
    ("AMPUP_MEMORY_ATLAS_PER_DAY", Gone::Now("it is 200")),
    ("AMPUP_MEMORY_TRANSCRIBE_MAX_MB", Gone::Now("it is 200")),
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
        "AMPUP_MEMORY_AGENT_POLL_SECONDS",
        Gone::Now("30 s, unless the agent is given --poll-seconds"),
    ),
    (
        "AMPUP_MEMORY_AGENT_SUPPORT_POLL_SECONDS",
        Gone::Now("5 s, unless the agent is given --support-poll-seconds"),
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
    (
        "AMPUP_MEMORY_ADVICE_STATE_DAYS",
        Gone::Now("a [state] item is served for 7 days"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_REFLECT",
        Gone::Now("long runs are always reflected on before notes are written from them"),
    ),
    ("AMPUP_MEMORY_ADVICE_TRIAL_DAYS", Gone::Now("14 days")),
    (
        "AMPUP_MEMORY_ADVICE_TRIAL_RUNS",
        Gone::Now("10 rewarded runs a side, or 3 for a person's own note"),
    ),
    ("AMPUP_MEMORY_ADVICE_EDIT_IDLE_DAYS", Gone::Now("14 days")),
    ("AMPUP_MEMORY_ADVICE_MIN_RIGHT", Gone::Now("4 runs")),
    (
        "AMPUP_MEMORY_ADVICE_FORMAT",
        Gone::Now("notes, unless a request's format says checklist"),
    ),
    ("AMPUP_MEMORY_ADVICE_BUDGET", Gone::Now("1,500 characters")),
    (
        "AMPUP_MEMORY_ADVICE_RETIRE_JUDGED",
        Gone::Now("only rewards somebody gave count toward retiring a note"),
    ),
    ("AMPUP_MEMORY_ADVICE_RETIRE_MIN", Gone::Now("8 runs a side")),
    ("AMPUP_MEMORY_ADVICE_RETIRE_MARGIN", Gone::Now("0.2")),
    (
        "AMPUP_MEMORY_ADVICE_GENERIC_GATE",
        Gone::Now("a team's notes are always checked for generic practice"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_MERGE",
        Gone::Now("conservative, unless an org's or team's advice_merge says aggressive"),
    ),
    ("AMPUP_MEMORY_ADVICE_REQUESTS_SECS", Gone::Now("every 30 s")),
    (
        "AMPUP_MEMORY_ADVICE_TRACES",
        Gone::Now("only an org's or team's advice_traces keeps them"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_TRACES_PER_DAY",
        Gone::Now("100,000 parts a person a day"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_LINE_VECTORS_BYTES",
        Gone::Now("300 MB, or 2% of the memory limit if that is less"),
    ),
    ("AMPUP_MEMORY_ADVICE_ROUTE_SHORTLIST", Gone::Now("60 lines")),
    (
        "AMPUP_MEMORY_ADVICE_DECIDE_KINDS",
        Gone::Now("150 kinds of task"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_DECIDE_WAIT_SECS",
        Gone::Now("5 s, or twice the model's slowest recent call if that is longer"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_FIT_WAIT_SECS",
        Gone::Now("8 s, or twice the model's slowest recent call if that is longer"),
    ),
    ("AMPUP_MEMORY_ADVICE_ROUTE_MIN", Gone::Now("0.6")),
    ("AMPUP_MEMORY_ADVICE_FIT_MIN", Gone::Now("0.5")),
    ("AMPUP_MEMORY_ADVICE_WHEN_MIN", Gone::Now("0.5")),
    ("AMPUP_MEMORY_ADVICE_WITHHOLD_MIN", Gone::Now("0.5")),
    ("AMPUP_MEMORY_ADVICE_ARRIVAL_MIN", Gone::Now("0.6")),
    (
        "AMPUP_MEMORY_ADVICE_FIT_ORDERS",
        Gone::Now("the fit check asks in 4 orders"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_ITEM_FILTER",
        Gone::Now("a note's items are always weighed for the request"),
    ),
    ("AMPUP_MEMORY_ADVICE_ITEM_MIN", Gone::Now("0.3")),
    (
        "AMPUP_MEMORY_ADVICE_EVAL",
        Gone::Now("only an org's or team's advice_eval runs evals"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_BLOCK",
        Gone::Now("only a final answer is ever blocked, once a session"),
    ),
    ("AMPUP_MEMORY_ADVICE_USEFUL_MIN", Gone::Now("0.5")),
    ("AMPUP_MEMORY_ADVICE_HAND_ON_MIN", Gone::Now("0.6")),
    (
        "AMPUP_MEMORY_ADVICE_HAND_ON_NO_MESSAGE_MIN",
        Gone::Now("0.7"),
    ),
    (
        "AMPUP_MEMORY_ADVICE_PROOF_SESSIONS",
        Gone::Now("5 sessions a side"),
    ),
    ("AMPUP_MEMORY_ADVICE_WAIT_MS", Gone::Now("1 s")),
    ("AMPUP_MEMORY_ADVICE_ASK_WAIT_MS", Gone::Now("30 s")),
    ("AMPUP_MEMORY_HOOK_ADVICE_WAIT_MS", Gone::Now("2 s")),
    ("AMPUP_MEMORY_EVENT_ROUTE_WAIT_MS", Gone::Now("800 ms")),
    ("AMPUP_MEMORY_FINAL_ROUTE_WAIT_MS", Gone::Now("6 s")),
    (
        "AMPUP_MEMORY_HANDOVER_HOLDOUT",
        Gone::Now("only an org's or team's handover_holdout withholds the handover"),
    ),
    (
        "AMPUP_MEMORY_INSTRUCTIONS",
        Gone::Now("only an org's or team's instructions setting changes them"),
    ),
    ("AMPUP_MEMORY_COMPILE_SECS", Gone::Now("every 60 s")),
    (
        "AMPUP_MEMORY_COMPILE_KIND",
        Gone::Now("an org's or team's compile_kind says, or compile --kind"),
    ),
    (
        "AMPUP_MEMORY_PROFILE_MODEL",
        Gone::Now("profiles are folded with the advice routing model"),
    ),
    ("AMPUP_MEMORY_SERVED_FACT_HOURS", Gone::Now("24 hours")),
    (
        "AMPUP_MEMORY_ADVICE_LEARN",
        Gone::Merged {
            into: "AMPUP_MEMORY_ADVICE_SECS",
            value: |v| v.eq_ignore_ascii_case("off").then(|| "0".to_string()),
        },
    ),
    (
        "AMPUP_MEMORY_ADVICE_LEARN_PEOPLE",
        Gone::Refused {
            restricts: |v| v.parse().is_ok_and(|n: usize| n > 2),
            instead: "a team note needs runs from 2 people; for more, set the org's or team's advice_learn_people",
        },
    ),
    (
        "AMPUP_MEMORY_ADVICE_CURATION",
        Gone::Refused {
            restricts: |v| (SWITCH.parse)(v) == Some(false),
            instead: "to stop notes being withheld, edited and merged, set the org's or team's advice_curation to false",
        },
    ),
    (
        "AMPUP_MEMORY_SERVED_FACT_CHECKS",
        Gone::Refused {
            restricts: |v| matches!(v, "off" | "false" | "0" | "shadow"),
            instead: "to stop served facts being checked and flagged, set the org's or team's fact_checks to false, or \
                      AMPUP_MEMORY_DECIDE=off on a server with no orgs",
        },
    ),
    ("AMPUP_MEMORY_SESSION_IDLE_SECS", Gone::Now("1,800 s")),
    (
        "AMPUP_MEMORY_SESSION_JUDGE_RETRY_SECS",
        Gone::Now("3,600 s, doubled after each failure"),
    ),
    ("AMPUP_MEMORY_SESSION_TRANSCRIPT_MB", Gone::Now("64 MiB")),
    (
        "AMPUP_MEMORY_STEP_KEEPS_PER_DAY",
        Gone::Now("20,000 a person"),
    ),
    ("AMPUP_MEMORY_FIRES_PER_DAY", Gone::Now("2,000 a person")),
    (
        "AMPUP_MEMORY_IMPORT_RUNS_PER_DAY",
        Gone::Now("100,000 a scope"),
    ),
    ("AMPUP_MEMORY_NEXT_SESSION_SECS", Gone::Now("a day")),
    ("AMPUP_MEMORY_REGRADE_DAYS", Gone::Now("30 days")),
    ("AMPUP_MEMORY_TASK_CUT_MIN", Gone::Now("0.7")),
    ("AMPUP_MEMORY_ABSENCE_HOURS", Gone::Now("24 hours")),
    ("AMPUP_MEMORY_ECHO_MINUTES", Gone::Now("60 minutes")),
    ("AMPUP_MEMORY_SCHEMA_GROWTH_HOURS", Gone::Now("24 hours")),
    ("AMPUP_MEMORY_NOTE_FACTS_SECS", Gone::Now("every 6 hours")),
    (
        "AMPUP_MEMORY_STEP_ADVICE_MAX_AGE_SECS",
        Gone::Now("1,800 s"),
    ),
    ("AMPUP_MEMORY_DIGEST_HOUR", Gone::Now("14:00 UTC")),
    ("AMPUP_MEMORY_DIGEST_CHECK_SECS", Gone::Now("every 900 s")),
    ("AMPUP_MEMORY_DREAM_SECS", Gone::Now("a day")),
    ("AMPUP_MEMORY_DREAM_LOOK_SECS", Gone::Now("every 3,600 s")),
    (
        "AMPUP_MEMORY_DREAM_CALLS",
        Gone::Now(
            "100 an audience, within AMPUP_MEMORY_DREAM_CALLS_PER_DAY; dream --calls for a pass by hand",
        ),
    ),
    ("AMPUP_MEMORY_DREAM_NAMES", Gone::Now("25 percent")),
    ("AMPUP_MEMORY_DREAM_PARALLEL", Gone::Now("8 calls")),
    (
        "AMPUP_MEMORY_DREAM_COMMIT_EVERY",
        Gone::Now("100 decisions"),
    ),
    ("AMPUP_MEMORY_DREAM_COMMIT_SECS", Gone::Now("120 s")),
    (
        "AMPUP_MEMORY_DREAM_CHECK",
        Gone::Now("an ending less likely than 0.6 waits for a person"),
    ),
    (
        "AMPUP_MEMORY_DREAM_AUDIENCES",
        Gone::Now("every audience with enough new facts is weighed"),
    ),
    ("AMPUP_MEMORY_DREAM_SKILLS_BUDGET", Gone::Now("10 minutes")),
    (
        "AMPUP_MEMORY_DREAM_JOB_NAMESPACE",
        Gone::Now("the pod's own namespace"),
    ),
    (
        "AMPUP_MEMORY_DREAM_JOB_API",
        Gone::Now("the cluster the pod runs in"),
    ),
    ("AMPUP_MEMORY_DREAM_LAUNCH_GRACE_SECS", Gone::Now("300 s")),
    ("AMPUP_MEMORY_PRUNE_UNDO_SECS", Gone::Now("30 days")),
    (
        "AMPUP_MEMORY_SHARE_END_ON_BASIS_LOSS",
        Gone::Now("a team rule fewer than share_people people still back always ends"),
    ),
    (
        "AMPUP_MEMORY_DREAM_RULES",
        Gone::Refused {
            restricts: |v| (SWITCH.parse)(v) == Some(false),
            instead: "to stop the dream merging and rewording a team's rules, take the scope out of AMPUP_MEMORY_DREAM_ON",
        },
    ),
    (
        "AMPUP_MEMORY_DREAM_SKILLS",
        Gone::Refused {
            restricts: |v| v.parse().is_ok_and(|n: usize| n == 0),
            instead: "to stop skills being revised at night, set the org's skill_review to false",
        },
    ),
    (
        "AMPUP_MEMORY_SHARE_PEOPLE",
        Gone::Refused {
            restricts: |v| v.parse().is_ok_and(|n: usize| n > 3),
            instead: "what 3 people said is shared; for more, set the org's or team's share_people",
        },
    ),
    (
        "AMPUP_MEMORY_TRAIN_LOG_UNTRACKED_DAYS",
        Gone::Refused {
            restricts: |v| v.parse().is_ok_and(|n: i64| n < 30),
            instead: "such calls are kept 30 days; to keep none, set the org's train_log to false or unset AMPUP_MEMORY_TRAIN_LOG",
        },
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
    if let Some(note) = role_note(name) {
        return Some(note);
    }
    let (_, gone) = REMOVED.iter().find(|(n, _)| *n == name)?;
    Some(match gone {
        Gone::Now(now) => format!("{name} is no longer a setting: {now}"),
        Gone::Merged { into, .. } => {
            format!(
                "{name} is {into} now (set that instead: the old name stops working in a later release)"
            )
        }
        Gone::Fixed { now, off, into } => {
            format!("{name} is no longer a setting: {now} ({into}=off does what {off} did)")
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
        let merged = match gone {
            Gone::Now(_) => None,
            Gone::Merged { into, value } => Some((*into, value(&v))),
            Gone::Fixed { off, into, .. } => Some((*into, (v == *off).then(|| "off".to_string()))),
            Gone::Refused { restricts, instead } => {
                if restricts(&v) {
                    found
                        .refused
                        .push(format!("{name} is no longer a setting: {instead}"));
                    continue;
                }
                None
            }
        };
        if let Some((into, new)) = merged {
            if let Some(new) = new {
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
        found.notes.extend(removed_note(name));
    }
    for n in &found.notes {
        eprintln!("{}: {n}", crate::naming::BIN);
    }
    let _ = FOUND.set(found);
}

/// The roles that each had a provider, address, key, region, command and model of their own. All call the models
/// `AMPUP_MEMORY_LLM` names now; these names are still read for two releases, and only where nothing goes anywhere
/// else for it ([`adopt_roles`]).
const ROLES: [&str; 9] = [
    "EXTRACT",
    "ADVICE",
    "ADVICE_ROUTE",
    "COMPILE",
    "DREAM",
    "JUDGE",
    "GRADE",
    "REPLAY",
    "ANSWER",
];
/// What a role's provider was reached with, now `AMPUP_MEMORY_LLM_…`.
const REACHED_WITH: [&str; 5] = ["URL", "KEY", "KEY_FILE", "REGION", "COMMAND"];
/// The roles whose own model is still read for them alone, and the setting that names it now.
const ROLE_MODELS: [(&str, &str); 7] = [
    ("COMPILE", "ADVICE_MODEL"),
    ("ADVICE_ROUTE", "LLM_MODEL"),
    ("DREAM", "LLM_MODEL"),
    ("JUDGE", "LLM_MODEL"),
    ("GRADE", "LLM_MODEL"),
    ("REPLAY", "LLM_MODEL"),
    ("AGGREGATE", "LLM_MODEL"),
];

/// What `AMPUP_MEMORY_<name>` is set to, trimmed; none where it is blank.
fn env(name: &str) -> Option<String> {
    let v = std::env::var(format!("{}{name}", crate::naming::ENV_PREFIX)).ok()?;
    Some(v.trim().to_string()).filter(|v| !v.is_empty())
}

/// `AMPUP_MEMORY_<role>_KEY`, else what the file `AMPUP_MEMORY_<role>_KEY_FILE` names holds.
fn env_key(role: &str) -> Option<String> {
    env(&format!("{role}_KEY")).or_else(|| {
        let held = std::fs::read_to_string(env(&format!("{role}_KEY_FILE"))?).ok()?;
        Some(held.trim().to_string()).filter(|k| !k.is_empty())
    })
}

/// The key the models' address is sent: [`LLM_KEY`], else what [`LLM_KEY_FILE`] holds.
pub fn llm_key() -> Option<String> {
    env_key("LLM")
}

/// `AMPUP_MEMORY_EXTRACT_<what>` (`URL`, `KEY`, which its `_FILE` gives too, `REGION` or `COMMAND`): what every
/// role's models were reached with before `AMPUP_MEMORY_LLM_<what>`. Read for two releases.
pub fn extract_with(what: &str) -> Option<String> {
    reached_with("EXTRACT", what)
}

/// The address `ask_memory`'s model was reached at by a setting of its own. Read for two releases.
pub fn answer_url() -> Option<String> {
    reached_with("ANSWER", "URL")
}

fn reached_with(role: &str, what: &str) -> Option<String> {
    match what {
        "KEY" => env_key(role),
        what => env(&format!("{role}_{what}")),
    }
}

/// The model `role` (of [`ROLE_MODELS`]) was given by its own setting. Read for two releases.
pub fn role_model(role: &str) -> Option<String> {
    debug_assert!(ROLE_MODELS.iter().any(|(r, _)| *r == role), "{role}");
    env(&format!("{role}_MODEL"))
}

/// [`removed_note`] of a role's own model setting.
fn role_note(name: &str) -> Option<String> {
    let setting = name.strip_prefix(crate::naming::ENV_PREFIX)?;
    if let Some((_, into)) = ROLE_MODELS
        .iter()
        .find(|(r, _)| setting.strip_suffix("_MODEL") == Some(r))
    {
        return Some(format!(
            "{name} is AMPUP_MEMORY_{into} now, one model for several roles: until the old name stops working, in a \
             later release, it still names this role's alone"
        ));
    }
    let (role, what) = ROLES.iter().find_map(|r| {
        let what = setting.strip_prefix(r)?.strip_prefix('_')?;
        REACHED_WITH.contains(&what).then_some((*r, what))
    })?;
    let also = match role {
        "EXTRACT" if !matches!(what, "KEY_FILE" | "REGION") => {
            ", with AMPUP_MEMORY_LLM in place of AMPUP_MEMORY_EXTRACT"
        }
        _ => "",
    };
    Some(format!(
        "{name} is AMPUP_MEMORY_LLM_{what} now (set that instead{also}: the old name stops working in a later release)"
    ))
}

/// Whether `role`, whose own setting names provider `v`, calls it now that every role calls `provider`.
fn calls(role: &str, v: &str, provider: Option<&str>) -> bool {
    // OpenRouter's Batch API is OpenRouter; what waits on an answer never went through it.
    let vendor = |p: &str| p.trim_end_matches("-batch").to_string();
    match role {
        "ANSWER" | "ADVICE_ROUTE" | "DREAM" | "REPLAY" => provider.map(vendor) == Some(vendor(v)),
        _ => provider == Some(v),
    }
}

fn elsewhere(role: &str, v: &str, by: &str, provider: Option<&str>) -> String {
    const P: &str = crate::naming::ENV_PREFIX;
    format!(
        "{P}{role} names a provider ({v}) that isn't {P}{by}'s ({}): every role calls the one {P}LLM names now, so \
         set that, turn off the roles that must not call it (as {P}JUDGE=off), and remove {P}{role} or set it to on",
        provider.unwrap_or("unset")
    )
}

/// Refuses a role whose own setting names another provider than `provider`, which `llm.json` or the environment has
/// every role call ([`adopt_roles`] sees the environment alone).
pub fn named_elsewhere(provider: &str) -> Option<String> {
    ROLES
        .into_iter()
        .filter(|r| !matches!(*r, "EXTRACT" | "ANSWER"))
        .find_map(|role| {
            let v = env(role)?.to_ascii_lowercase();
            let named = (PROVIDER.parse)(&v).is_some() && (SWITCH.parse)(&v).is_none();
            (named && !calls(role, &v, Some(provider)))
                .then(|| elsewhere(role, &v, "LLM", Some(provider)))
        })
}

/// Says which of the roles' own settings are set, and refuses those by which a role's calls, or a key, would go
/// somewhere else than before now that every role calls the one provider: each such refusal names both settings.
/// Nothing is written to the environment: what reads the old names reads them where they stand.
fn adopt_roles(found: &mut Found) {
    const P: &str = crate::naming::ENV_PREFIX;
    let lower = |name: &str| env(name).map(|v| v.to_ascii_lowercase());
    let (extract, llm) = (lower("EXTRACT"), lower("LLM"));
    if let (Some(e), Some(l)) = (&extract, &llm)
        && e != l
    {
        found.refused.push(format!(
            "{P}EXTRACT and {P}LLM, the same setting by two names, say different things: remove {P}EXTRACT"
        ));
    }
    // With its first name set, none of the family's other settings was ever read: one that would be now is refused.
    for what in ["URL", "KEY", "COMMAND", "MODEL"] {
        let (old, new) = (reached_with("EXTRACT", what), reached_with("LLM", what));
        // Nothing set before this read it: `LLM_KEY_FILE` holds the key of whichever name is set.
        let file = what == "KEY" && old.is_none() && env("LLM_KEY").is_none();
        if new.is_some() && new != old && !file && (extract.is_some() || old.is_some()) {
            found.refused.push(match &old {
                Some(_) => format!(
                    "{P}EXTRACT_{what} and {P}LLM_{what} say different things: remove {P}EXTRACT_{what}"
                ),
                None => format!(
                    "{P}LLM_{what} isn't read beside {P}EXTRACT: set {P}LLM in place of {P}EXTRACT"
                ),
            });
        }
    }
    if let (Some(old), Some(new)) = (env("EXTRACT_REGION"), env("LLM_REGION"))
        && old != new
    {
        found.refused.push(format!(
            "{P}EXTRACT_REGION and {P}LLM_REGION say different things: remove {P}EXTRACT_REGION"
        ));
    }

    // Whose models every role calls, by which setting.
    let (by, provider) = match (extract, llm) {
        (Some(e), _) => ("EXTRACT", Some(e)),
        (None, Some(l)) => ("LLM", Some(l)),
        _ if env("LLM_URL").is_some() => ("LLM_URL", Some("openai".to_string())),
        _ if env("LLM_COMMAND").is_some() => ("LLM_COMMAND", Some("command".to_string())),
        _ if env_key("EXTRACT").is_some()
            || std::env::var("OPENROUTER_API_KEY").is_ok_and(|k| !k.trim().is_empty()) =>
        {
            ("LLM", Some("openrouter".to_string()))
        }
        _ => ("LLM", None),
    };
    for role in ROLES {
        let given = lower(role);
        let named = given.as_deref().filter(|v| (SWITCH.parse)(v).is_none());
        let off = given.as_deref().and_then(SWITCH.parse) == Some(false);
        // `ask_memory` may be answered by another provider: with that one's own key, never this one's.
        let same = role == "EXTRACT" || named.is_none_or(|v| calls(role, v, provider.as_deref()));
        if role == "REPLAY" && off {
            found.refused.push(format!(
                "{P}REPLAY is no longer a setting: a replay is only ever asked for by a person, on the models the \
                 other roles call; {P}LLM=off offers none"
            ));
        } else if role == "REPLAY" && given.is_some() && same {
            found.notes.push(format!(
                "{P}REPLAY is no longer a setting: replays are asked on the models {P}LLM names"
            ));
        } else if let Some(v) = named
            && !matches!(role, "EXTRACT" | "ANSWER")
            && (PROVIDER.parse)(v).is_some()
        {
            match same {
                true => found.notes.push(format!(
                    "{P}{role} is on or off now, and {P}LLM names the provider (a provider's name here stops working \
                     in a later release)"
                )),
                false => found.refused.push(elsewhere(role, v, by, provider.as_deref())),
            }
        }
        for what in REACHED_WITH {
            let name = format!("{role}_{what}");
            if env(&name).is_none() {
                continue;
            }
            let kind = what.trim_end_matches("_FILE");
            let every = reached_with("EXTRACT", kind).or_else(|| reached_with("LLM", kind));
            // Nothing reads it: the role is off, or nothing answers.
            let idle = off || (role == "ANSWER" && given.is_none());
            if role == "EXTRACT" || idle || (same && reached_with(role, kind) == every) {
                // The engine asks for this one, where answers went to their provider's own address before.
                if (role, what) != ("ANSWER", "URL") {
                    found.notes.extend(role_note(&format!("{P}{name}")));
                }
            } else if role == "ANSWER" && !same {
                found.refused.push(format!(
                    "{P}{name} is no longer a setting: where {P}ANSWER names another provider than {P}{by}, it is \
                     reached at its own address with its own variable (OPENROUTER_API_KEY, OPENAI_API_KEY, ...)"
                ));
            } else {
                found.refused.push(format!(
                    "{P}{name} isn't what {P}LLM_{kind} says: every role's calls go to one address with one key now, \
                     so set {P}LLM_{kind} for them all, or remove {P}{name}"
                ));
            }
        }
    }
    for (role, into) in ROLE_MODELS {
        let name = format!("{role}_MODEL");
        match (env(&name), env(into)) {
            (Some(old), Some(new)) if old != new => found.refused.push(format!(
                "{P}{name} and {P}{into}, which took it over, say different things: remove {P}{name}"
            )),
            (Some(_), _) => found.notes.extend(role_note(&format!("{P}{name}"))),
            (None, _) => {}
        }
    }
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
