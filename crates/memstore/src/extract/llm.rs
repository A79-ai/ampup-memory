//! The one provider every role's models are called at (extracting, sharing, compiling, learning advice, judging,
//! grading, routing, dreaming, replaying), so a laptop runs on one local model (or one key) and no role's calls, nor
//! its key, go anywhere else.
//!
//! - `AMPUP_MEMORY_LLM`: `openrouter`, `openrouter-batch` (its Batch API, for experiments), `openai` (or any
//!   OpenAI-compatible server: LM Studio, llama.cpp's server, vLLM), `anthropic`, `gemini` (a Gemini API key,
//!   `GEMINI_API_KEY` or `GOOGLE_API_KEY`), `ollama` (a local Ollama, through its own chat API), `claude` or `codex`
//!   (the coding agent's CLI the person is signed in to, run for each call: [`super::command`]), `command`
//!   (`claude`, `codex` or any command line `AMPUP_MEMORY_LLM_COMMAND` names), `bedrock`, `vertex`, `cortex`, or
//!   `off`. Unset, OpenRouter where there is an `OPENROUTER_API_KEY`, else none.
//! - `AMPUP_MEMORY_LLM_COMMAND`: the command `command` runs (default: `claude`, else `codex`, whichever is
//!   installed). Set alone, it means `command`.
//! - `AMPUP_MEMORY_LLM_MODEL`: one model for every role, the strong ones too (default for `ollama`:
//!   [`OLLAMA_MODEL`]; for another provider, its own small one, and its strong one to learn and compile, which
//!   `AMPUP_MEMORY_ADVICE_MODEL` names).
//! - `AMPUP_MEMORY_LLM_URL`: the server's base URL (default for `ollama`: [`OLLAMA_URL`]). Set alone, it means
//!   `openai` at that URL.
//! - `AMPUP_MEMORY_LLM_KEY` (or `_KEY_FILE`): the key it is sent. Unset, the provider's own variable, never sent to a
//!   URL named here.
//! - `AMPUP_MEMORY_LLM_REGION`: where `bedrock` and `vertex` run.
//! - `AMPUP_MEMORY_LLM_CONTEXT`: the context Ollama is asked to load the model with, in tokens (32,768
//!   by default: a prompt of 60,000 characters is about 15,000, with room for the reply).
//!
//! `AMPUP_MEMORY_EXTRACT` is `AMPUP_MEMORY_LLM`'s first name, and `AMPUP_MEMORY_EXTRACT_MODEL` the model of the roles
//! that followed extraction's: AWS stacks in the field carry both and can't be rewritten, so they stay, meaning what
//! they always did. [`chosen`] doesn't count them.
//!
//! Ollama is asked through its own `/api/chat`, not its OpenAI-compatible `/v1`, because only its own API takes
//! the context size per request (`options.num_ctx`): `/v1` ignores it, and the server's default (4,096 tokens on
//! a machine with little memory) silently cuts the front off a prompt of up to 60,000 characters, the
//! instructions included, with no error to see.
//!
//! `serve --local` keeps a choice made at its first run ([`first_run`]) in `llm.json` in its directory: read as
//! these variables are, under them (a variable set wins), and only by that server.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::settings;

/// Where Ollama answers unless `AMPUP_MEMORY_LLM_URL` says otherwise.
pub const OLLAMA_URL: &str = "http://localhost:11434";
/// The model asked through Ollama unless `AMPUP_MEMORY_LLM_MODEL` names another: small
/// (a 1.9 GB download), quick on a laptop, with a 32k-token context and JSON it keeps to. A larger one
/// (`qwen2.5:7b`, `qwen2.5:14b`) learns better advice where the machine has the memory.
pub const OLLAMA_MODEL: &str = "qwen2.5:3b";

/// Google's OpenAI-compatible endpoint for the Gemini API, which a Gemini API key reaches.
pub const GEMINI_URL: &str = "https://generativelanguage.googleapis.com/v1beta/openai";
/// The Gemini model each call goes to unless `AMPUP_MEMORY_LLM_MODEL` names another.
pub const GEMINI_MODEL: &str = "gemini-3.8-flash";
/// The Gemini model the memory learns with (compiling, learning advice, dreaming over notes): Google's alias for
/// its current Pro model.
pub const GEMINI_STRONG_MODEL: &str = "gemini-pro-latest";

/// The switch: a backend, and what it is reached with.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Llm {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// For `command`: the CLI (`claude`, `codex`, kept as the path it was found at) or command line it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// What `serve --local` read from its `llm.json` (or was told at its first run), for this process.
static SAVED: OnceLock<Llm> = OnceLock::new();

fn var(k: &str) -> Option<String> {
    std::env::var(k)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// The backend the environment's switch names: `AMPUP_MEMORY_LLM`, else `openai` where `AMPUP_MEMORY_LLM_URL` is
/// set, else `command` where `AMPUP_MEMORY_LLM_COMMAND` is.
fn env_provider() -> Option<String> {
    (settings::LLM.given())
        .or_else(|| settings::LLM_URL.given().map(|_| "openai"))
        .or_else(|| settings::LLM_COMMAND.given().map(|_| "command"))
        .map(String::from)
}

/// The switch the environment sets, else the one `serve --local` saved, with `AMPUP_MEMORY_LLM_MODEL`, `_KEY` and
/// `_COMMAND` over the saved ones; None where neither sets one.
pub fn configured() -> Option<Llm> {
    let provider = env_provider();
    let (provider, base) = match provider {
        Some(p) => (p, Llm::default()),
        // "No learning", chosen while there was no key: an OpenRouter key set since turns the default on.
        None => {
            let saved = SAVED.get().cloned()?;
            if saved.provider == "off" && var("OPENROUTER_API_KEY").is_some() {
                return None;
            }
            (saved.provider.clone(), saved)
        }
    };
    Some(Llm {
        provider: provider.to_ascii_lowercase(),
        url: settings::LLM_URL.given().or(base.url),
        model: settings::LLM_MODEL.given().or(base.model),
        key: settings::llm_key().or(base.key),
        command: settings::LLM_COMMAND.given().or(base.command),
    })
}

/// Where a role's calls go, and what with.
#[derive(Clone, Default)]
pub(crate) struct Route {
    pub provider: String,
    /// The setting that named the provider, for an error.
    pub by: &'static str,
    /// Its address, where it isn't the provider's own.
    pub url: Option<String>,
    /// The address is `AMPUP_MEMORY_EXTRACT_URL`'s, which was sent the provider's own variable.
    old_url: bool,
    pub key: Option<String>,
    pub region: Option<String>,
    pub command: Option<String>,
    /// The model of every role.
    pub model: Option<String>,
}

impl Route {
    /// Every role's: `AMPUP_MEMORY_EXTRACT`, else the switch ([`configured`]), else OpenRouter where there is a key
    /// for it; None where nothing names one. May be `off`.
    pub(crate) fn of_roles() -> Option<Self> {
        Self::named_by(settings::EXTRACT.given())
    }

    /// [`Route::of_roles`] for grading, which `AMPUP_MEMORY_EXTRACT=off` leaves on: only `AMPUP_MEMORY_GRADE=off`
    /// and `AMPUP_MEMORY_LLM=off` stop it.
    pub(crate) fn of_grading() -> Option<Self> {
        Self::named_by(settings::EXTRACT.given().filter(|p| *p != "off"))
    }

    fn named_by(extract: Option<&str>) -> Option<Self> {
        let key = settings::extract_with("KEY");
        let route = match extract {
            Some(p) => Self {
                provider: p.into(),
                by: settings::EXTRACT.name,
                // `AMPUP_MEMORY_LLM_KEY_FILE`'s: `LLM_KEY` beside `EXTRACT` is refused at start.
                key: settings::llm_key(),
                region: settings::LLM_REGION.given(),
                ..Self::default()
            },
            None => match configured() {
                Some(l) => Self::of_switch(l),
                None if key.is_some() || var("OPENROUTER_API_KEY").is_some() => Self {
                    provider: "openrouter".into(),
                    by: settings::LLM.name,
                    ..Self::default()
                },
                None => return None,
            },
        };
        let url = settings::extract_with("URL");
        Some(Self {
            old_url: url.is_some(),
            url: url.or(route.url),
            key: key.or(route.key),
            region: settings::extract_with("REGION").or(route.region),
            command: settings::extract_with("COMMAND").or(route.command),
            ..route
        })
    }

    /// The switch's alone.
    pub(crate) fn of_switch(l: Llm) -> Self {
        Self {
            provider: l.provider,
            by: settings::LLM.name,
            url: l.url,
            old_url: false,
            key: l.key,
            region: settings::LLM_REGION.given(),
            command: l.command,
            model: l.model,
        }
    }

    /// `ask_memory`'s, on the provider `AMPUP_MEMORY_ANSWER` names: every role's where that is theirs, else that
    /// provider's own address with its own variable, and never the key or address of theirs.
    pub(crate) fn of_answers(provider: &str) -> Self {
        let vendor = |p: &str| p.trim_end_matches("-batch") == provider.trim_end_matches("-batch");
        let roles = Self::of_roles();
        let region = match &roles {
            Some(r) if matches!(r.provider.as_str(), "bedrock" | "vertex") => None,
            _ => settings::extract_with("REGION").or_else(|| settings::LLM_REGION.given()),
        };
        let mut route = Self {
            provider: provider.into(),
            by: settings::ANSWER.name,
            ..roles.filter(|r| vendor(&r.provider)).unwrap_or(Self {
                region,
                ..Self::default()
            })
        };
        // At the provider's own address its small model answers, not the one the other roles call. A server of one's
        // own may have no other.
        if (route.url.as_deref()).is_none_or(|u| route.old_url || providers_own(provider, u)) {
            route.model = None;
        }
        route
    }

    /// The address answers are asked at where it is the switch's (`AMPUP_MEMORY_LLM_URL`, or `llm.json`'s): under
    /// `AMPUP_MEMORY_EXTRACT_URL` they always were.
    fn of_answers_url() -> Option<String> {
        let r = Self::of_answers(settings::ANSWER.given()?);
        r.url.filter(|_| !r.old_url)
    }

    /// With `model` where one is given.
    pub(crate) fn with_model(self, model: Option<String>) -> Self {
        Self {
            model: model.or(self.model),
            ..self
        }
    }

    /// Through the provider's synchronous API, for work that waits on its answers: the Batch API's take minutes.
    pub(crate) fn unbatched(mut self) -> Self {
        if self.provider == "openrouter-batch" {
            self.provider = "openrouter".into();
        }
        self
    }

    /// Whether the provider's own variable may go to the address: it is the provider's own, or `EXTRACT_URL` names
    /// one of the provider's. A key set for a provider is never sent to anybody else.
    pub(crate) fn own_address(&self) -> bool {
        match &self.url {
            None => true,
            Some(u) => self.old_url && providers_own(&self.provider, u),
        }
    }

    /// Refuses `AMPUP_MEMORY_EXTRACT_URL` where it is somebody else's address and the key it was sent is the
    /// provider's own variable (`own`: whether there is one). An address `AMPUP_MEMORY_LLM_URL` names never was.
    pub(crate) fn key_stays(&self, own: bool) -> Result<()> {
        // `llm.json`'s key is for its own address too.
        let given = settings::extract_with("KEY").or_else(settings::llm_key);
        let own = own || self.key.is_some();
        if self.old_url && given.is_none() && own && !self.own_address() {
            anyhow::bail!(
                "AMPUP_MEMORY_EXTRACT_URL isn't {}'s own address, so {} isn't sent to it any more: set \
                 AMPUP_MEMORY_LLM_URL in its place (with AMPUP_MEMORY_LLM for AMPUP_MEMORY_EXTRACT), and the key it \
                 takes, if any, as AMPUP_MEMORY_LLM_KEY",
                self.provider,
                match self.provider.as_str() {
                    "bedrock" => "AWS_BEARER_TOKEN_BEDROCK",
                    "vertex" => "a Google access token",
                    "cortex" => "SNOWFLAKE_PAT",
                    p => vendor_keys(p)
                        .iter()
                        .find(|k| var(k).is_some())
                        .unwrap_or(&"its key"),
                }
            );
        }
        Ok(())
    }
}

/// Whether `url` is one of `provider`'s own API addresses, over TLS.
pub(crate) fn providers_own(provider: &str, url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = u.host_str().filter(|_| u.scheme() == "https") else {
        return false;
    };
    let is = |own: &str| host == own || host.ends_with(&format!(".{own}"));
    match provider {
        "openrouter" | "openrouter-batch" => is("openrouter.ai"),
        "openai" => is("api.openai.com"),
        "anthropic" => is("api.anthropic.com"),
        "gemini" => is("generativelanguage.googleapis.com"),
        "vertex" => is("aiplatform.googleapis.com") || host.ends_with("-aiplatform.googleapis.com"),
        "cortex" => is("snowflakecomputing.com"),
        "bedrock" => {
            host.split('.')
                .any(|l| l == "bedrock-runtime" || l == "bedrock-runtime-fips")
                && is("amazonaws.com")
        }
        _ => false,
    }
}

/// Refuses `ask_memory` on the roles' own provider where they are called at another address than the provider's and
/// answers went to the provider's, with its variable: they go where the rest go now, and never without a word.
fn answers_stay() -> Result<()> {
    let (Some(p), Some(url)) = (settings::ANSWER.given(), Route::of_answers_url()) else {
        return Ok(());
    };
    if vendor_key(p).is_some() && settings::answer_url().is_none() && !providers_own(p, &url) {
        anyhow::bail!(
            "AMPUP_MEMORY_ANSWER={p} was asked at {p}'s own address: it is asked at AMPUP_MEMORY_LLM_URL's now, as \
             every role on that provider is. Set AMPUP_MEMORY_ANSWER_URL to that address too, to say so (it is read \
             for this alone, and no more in a later release), or AMPUP_MEMORY_ANSWER to another provider, or off"
        );
    }
    Ok(())
}

/// Refuses to start where a key can't be read, or would no longer reach the address it was sent to
/// ([`Route::key_stays`]). After [`settings::check`], whose settings it reads.
pub fn check() -> Result<()> {
    if let (None, Some(f)) = (settings::LLM_KEY.given(), settings::LLM_KEY_FILE.given()) {
        std::fs::read_to_string(&f).with_context(|| format!("AMPUP_MEMORY_LLM_KEY_FILE: {f}"))?;
    }
    if let Some(r) = Route::of_roles() {
        r.key_stays(match r.provider.as_str() {
            "bedrock" => var("AWS_BEARER_TOKEN_BEDROCK").is_some(),
            "vertex" => true,
            "cortex" => crate::platform::snowflake_pat().is_some(),
            p => vendor_key(p).is_some(),
        })?;
    }
    answers_stay()?;
    crate::decide::check()
}

/// Whether the one switch decides where model calls go: the environment sets it, or `serve --local` read a choice
/// from `llm.json` (even one an OpenRouter key set since overrides, [`configured`]). Then no other key in the
/// environment is reached for (a decisions model, say).
pub fn chosen() -> bool {
    env_provider().is_some() || SAVED.get().is_some()
}

/// The context Ollama is asked to load the model with (`AMPUP_MEMORY_LLM_CONTEXT`).
pub fn ollama_context() -> u32 {
    settings::LLM_CONTEXT.get()
}

/// An Ollama base URL as given (`http://host:11434`, with or without `/v1` or `/api`), as its own API's base.
pub fn ollama_base(url: &str) -> String {
    let u = url.trim_end_matches('/');
    u.strip_suffix("/v1")
        .or_else(|| u.strip_suffix("/api"))
        .unwrap_or(u)
        .to_string()
}

/// `dir/llm.json`: what `serve --local` chose at its first run.
fn file(dir: &Path) -> PathBuf {
    dir.join("llm.json")
}

/// What `dir/llm.json` holds, if anything.
fn read(dir: &Path) -> Result<Option<Llm>> {
    let f = file(dir);
    match std::fs::read_to_string(&f) {
        Ok(s) => Ok(Some(
            serde_json::from_str(&s).with_context(|| format!("{}", f.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::from(e).context(format!("{}", f.display()))),
    }
}

/// Writes `dir/llm.json`, readable by its owner alone (it may hold a key).
fn write(dir: &Path, llm: &Llm) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let f = file(dir);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut w = o.open(&f).with_context(|| format!("{}", f.display()))?;
    // The mode above is only a new file's: one there already is made the owner's alone too.
    #[cfg(unix)]
    w.set_permissions(
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
    )?;
    std::io::Write::write_all(&mut w, serde_json::to_string_pretty(llm)?.as_bytes())?;
    Ok(())
}

/// What `dir/llm.json` holds, if anything (for `service status`: never show its key).
pub fn saved(dir: &Path) -> Result<Option<Llm>> {
    read(dir)
}

/// A vendor's own key variables, for the backends that have them: the first is the one a key alone in the
/// environment chooses its vendor by ([`adopt_env`]); `GOOGLE_API_KEY`, set for many Google APIs, is read only
/// where Gemini is chosen.
fn vendor_keys(provider: &str) -> &'static [&'static str] {
    match provider {
        "openrouter" | "openrouter-batch" => &["OPENROUTER_API_KEY"],
        "anthropic" => &["ANTHROPIC_API_KEY"],
        "openai" => &["OPENAI_API_KEY"],
        "gemini" => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        _ => &[],
    }
}

/// The key a vendor's variables hold, if any.
fn vendor_key(provider: &str) -> Option<String> {
    vendor_keys(provider).iter().find_map(|k| var(k))
}

/// `command`'s CLI or command line, as it is saved: `claude` or `codex` (the name `AMPUP_MEMORY_LLM` gives, or
/// `AMPUP_MEMORY_LLM_COMMAND`) kept as the path it is found at, since a background service's PATH may not reach
/// it; a command line as it is. None for any other backend, and where neither CLI is installed.
fn command_of(provider: &str) -> Option<String> {
    let named = (settings::LLM_COMMAND.given())
        .or_else(|| matches!(provider, "claude" | "codex").then(|| provider.to_string()));
    if !matches!(provider, "command" | "claude" | "codex") {
        return None;
    }
    let line = named.or_else(|| {
        ["claude", "codex"]
            .into_iter()
            .find(|n| super::command::find(n).is_some())
            .map(String::from)
    })?;
    Some(match super::command::Cli::parse(&line) {
        super::command::Cli::Claude(p) | super::command::Cli::Codex(p) => p.display().to_string(),
        super::command::Cli::Shell(l) => l,
    })
}

/// For a server that runs without this environment (`ampup-memory service install`): keeps the model this
/// environment names in `dir/llm.json`, where that server reads it, key included (the file is the owner's
/// alone). `AMPUP_MEMORY_LLM` (or `_URL`) wins, with `_MODEL` and `_KEY` (else, at the vendor's own address, the
/// vendor's key variable);
/// else a vendor's key (`OPENROUTER_API_KEY`, then `ANTHROPIC_API_KEY`, then `OPENAI_API_KEY`) is kept where
/// nothing is saved, no model was chosen, or the same vendor was (its key refreshed). A different backend chosen
/// before (a local Ollama) is kept: `AMPUP_MEMORY_LLM` switches it. Says what it did, never the key; None where
/// the environment names no model.
pub fn adopt_env(dir: &Path) -> Result<Option<String>> {
    let saved = read(dir)?;
    let want = match env_provider() {
        Some(p) => {
            let url = settings::LLM_URL.given();
            // The vendor's own variable is for the vendor's own address alone.
            let own = url.as_ref().is_none_or(|u| providers_own(&p, u));
            let key = settings::llm_key().or_else(|| vendor_key(&p).filter(|_| own));
            if key.is_none() && vendor_key(&p).is_some() {
                eprintln!(
                    "model: {p}'s key isn't saved, as AMPUP_MEMORY_LLM_URL isn't {p}'s own address: set \
                     AMPUP_MEMORY_LLM_KEY where it takes a key"
                );
            }
            let command = command_of(&p);
            Llm {
                url,
                model: settings::LLM_MODEL.given(),
                key: if p == "off" || command.is_some() {
                    None
                } else {
                    key
                },
                // `claude` and `codex` are `command` with that CLI.
                provider: if command.is_some() {
                    "command".into()
                } else {
                    p
                },
                command,
            }
        }
        None => {
            let vendors = ["openrouter", "anthropic", "openai", "gemini"];
            let has = |p: &str| vendor_keys(p).first().and_then(|k| var(k));
            let chosen = saved.as_ref().map(|s| s.provider.as_str());
            match chosen {
                // The vendor chosen before: its key refreshed, its model and URL kept.
                Some(p)
                    if vendors.contains(&p)
                        && has(p).is_some()
                        && (saved.as_ref().and_then(|s| s.url.as_ref()))
                            .is_none_or(|u| providers_own(p, u)) =>
                {
                    Llm {
                        key: has(p),
                        ..saved.clone().unwrap_or_default()
                    }
                }
                None | Some("off") => match vendors.iter().find(|p| has(p).is_some()) {
                    Some(p) => Llm {
                        provider: p.to_string(),
                        key: has(p),
                        model: settings::LLM_MODEL.given(),
                        url: None,
                        command: None,
                    },
                    None => return Ok(None),
                },
                Some(p) => {
                    return Ok(vendors.iter().find(|v| has(v).is_some()).map(|v| {
                        format!(
                            "model: keeping {p}, chosen before ({}), not {} from {}: set AMPUP_MEMORY_LLM={v} to switch",
                            file(dir).display(),
                            v,
                            vendor_keys(v).first().copied().unwrap_or_default()
                        )
                    }));
                }
            }
        }
    };
    let what = describe(&want);
    if saved.as_ref() == Some(&want) {
        return Ok(Some(format!(
            "model: {what}, as saved in {}",
            file(dir).display()
        )));
    }
    write(dir, &want)?;
    Ok(Some(format!(
        "model: {what}, saved in {} (readable by you alone)",
        file(dir).display()
    )))
}

/// A saved choice in words, without its key.
pub fn describe(l: &Llm) -> String {
    if l.provider == "off" {
        return "none (memory is kept and searched, nothing is extracted)".into();
    }
    let mut s = match &l.command {
        Some(c) if l.provider == "command" => format!(
            "{} (signed in as you are)",
            super::command::Cli::parse(c).describe()
        ),
        _ => l.provider.clone(),
    };
    if let Some(m) = &l.model {
        s += &format!(" {m}");
    }
    if let Some(u) = &l.url {
        s += &format!(" at {u}");
    }
    if l.key.is_some() {
        s += " with a key";
    }
    s
}

/// The models a local Ollama has pulled, or None where it doesn't answer at `base`.
async fn ollama_models(base: &str) -> Option<Vec<String>> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .ok()?;
    let v: serde_json::Value = client
        .get(format!("{}/api/tags", ollama_base(base)))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    Some(
        v["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["name"].as_str().map(String::from))
            .collect(),
    )
}

/// How to turn learning on, for a server that has no model and asks no one.
pub const HOW: &str = "to learn from what it keeps, set OPENROUTER_API_KEY (or AMPUP_MEMORY_LLM=openai with \
OPENAI_API_KEY, anthropic with ANTHROPIC_API_KEY, or gemini with GEMINI_API_KEY); or AMPUP_MEMORY_LLM=claude or \
codex to use the Claude Code or Codex you are signed in to (or command, with AMPUP_MEMORY_LLM_COMMAND naming a \
command that reads a prompt on stdin and answers on stdout); or run Ollama and set AMPUP_MEMORY_LLM=ollama (model \
qwen2.5:3b unless AMPUP_MEMORY_LLM_MODEL names another); or run `ampup-memory serve --local` (or, for the background \
service, `ampup-memory service install`) in a terminal to choose";

/// `serve --local`'s first run: reads the choice `dir/llm.json` keeps, and where there is none and nothing else
/// names a model, asks at the terminal: a key to paste, the local Ollama, or no learning. The answer is kept in
/// `dir/llm.json` so it isn't asked again (the variables still win). With no terminal, nothing is asked: the
/// server runs as before, and says how to turn learning on. A key is never shown or logged.
pub async fn first_run(dir: &Path) -> Result<()> {
    let saved = read(dir)?;
    let decided = saved.is_some()
        || settings::EXTRACT.given().is_some()
        || super::Extractor::from_env()?.is_some();
    if let Some(s) = saved {
        let _ = SAVED.set(s);
        // What the environment alone says of where the roles' calls go was checked at start: not this choice.
        if let Some(e) = Route::of_roles().and_then(|r| settings::named_elsewhere(&r.provider)) {
            anyhow::bail!("{e}");
        }
        answers_stay()?;
    }
    if decided {
        announce().await;
        return Ok(());
    }
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        eprintln!(
            "ampup-memory: no model: memory is kept and searched, nothing is extracted; {HOW}"
        );
        return Ok(());
    }
    let base = settings::LLM_URL
        .given()
        .unwrap_or_else(|| OLLAMA_URL.into());
    let ollama = ollama_models(&base).await;
    let clis: Vec<&str> = ["claude", "codex"]
        .into_iter()
        .filter(|n| super::command::find(n).is_some())
        .collect();
    eprintln!(
        "\nAmpUp Memory learns facts and advice from what it keeps with a language model, and none is set up.\n  \
         1. Paste an API key (OpenRouter, OpenAI, Anthropic or Gemini)\n  2. {}\n  3. {}\n  4. Continue without \
         learning: memory is kept and searched by keyword and meaning, nothing is extracted",
        match &clis[..] {
            [] => "Use the Claude Code or Codex you are signed in to (neither is installed here)"
                .to_string(),
            c => format!(
                "Use the {} you are signed in to: each model call runs it, with no tools (slower than a key; \
                 your plan's usage applies)",
                c.iter()
                    .map(|n| if *n == "claude" {
                        "Claude Code"
                    } else {
                        "Codex"
                    })
                    .collect::<Vec<_>>()
                    .join(" or ")
            ),
        },
        match &ollama {
            Some(m) if m.is_empty() => format!(
                "Use Ollama on this machine (it answers at {base} but has no model: `ollama pull {OLLAMA_MODEL}`)"
            ),
            Some(m) => format!("Use Ollama on this machine ({})", m.join(", ")),
            None => format!(
                "Use Ollama on this machine (not answering at {base}: install it from ollama.com, run \
                 `ollama pull {OLLAMA_MODEL}`)"
            ),
        }
    );
    let choice = ask("Choose 1, 2, 3 or 4 [4]: ")?;
    let llm = match choice.as_deref().map(str::trim) {
        Some("2") if !clis.is_empty() => {
            let cli = match &clis[..] {
                [one] => one.to_string(),
                _ => ask("Which: claude or codex [claude]: ")?
                    .map(|a| a.trim().to_ascii_lowercase())
                    .filter(|a| a == "codex")
                    .unwrap_or_else(|| "claude".into()),
            };
            Llm {
                provider: "command".into(),
                command: super::command::find(&cli).map(|p| p.display().to_string()),
                ..Default::default()
            }
        }
        Some("2") => {
            eprintln!(
                "Neither Claude Code nor Codex is installed: continuing without learning (asked again next time)"
            );
            return Ok(());
        }
        Some("1") => {
            let key = ask_hidden("Key (not shown): ")?.trim().to_string();
            let provider = match key.as_str() {
                "" => None,
                k if k.starts_with("sk-or-") => Some("openrouter".to_string()),
                k if k.starts_with("sk-ant-") => Some("anthropic".to_string()),
                k if k.starts_with("sk-") => Some("openai".to_string()),
                k if k.starts_with("AIza") => Some("gemini".to_string()),
                _ => ask("Whose key is it: openrouter, openai, anthropic or gemini? ")?
                    .map(|a| a.trim().to_ascii_lowercase())
                    .filter(|a| {
                        ["openrouter", "openai", "anthropic", "gemini"].contains(&a.as_str())
                    }),
            };
            let Some(provider) = provider else {
                eprintln!("No key saved: continuing without learning (asked again next time)");
                return Ok(());
            };
            Llm {
                provider,
                key: Some(key),
                ..Default::default()
            }
        }
        Some("3") => {
            let models = ollama.clone().unwrap_or_default();
            let model = match models.len() {
                0 => OLLAMA_MODEL.to_string(),
                1 => models[0].clone(),
                _ => {
                    let default = models
                        .iter()
                        .find(|m| m.as_str() == OLLAMA_MODEL)
                        .unwrap_or(&models[0])
                        .clone();
                    let a = ask(&format!("Which model [{default}]: "))?;
                    match a.map(|a| a.trim().to_string()).filter(|a| !a.is_empty()) {
                        Some(a) => a
                            .parse::<usize>()
                            .ok()
                            .and_then(|n| models.get(n.wrapping_sub(1)).cloned())
                            .unwrap_or(a),
                        None => default,
                    }
                }
            };
            if !models.contains(&model) {
                eprintln!(
                    "Ollama has no {model} yet: run `ollama pull {model}`; extraction waits for it meanwhile"
                );
            }
            Llm {
                provider: "ollama".into(),
                url: settings::LLM_URL.given(),
                model: Some(model),
                ..Default::default()
            }
        }
        _ => Llm {
            provider: "off".into(),
            ..Default::default()
        },
    };
    save(dir, llm).await
}

/// Keeps `llm` in `dir/llm.json`, and this process uses it.
async fn save(dir: &Path, llm: Llm) -> Result<()> {
    write(dir, &llm)?;
    eprintln!(
        "Saved in {} (delete it to be asked again; AMPUP_MEMORY_LLM and the other variables override it)",
        file(dir).display()
    );
    let _ = SAVED.set(llm);
    announce().await;
    Ok(())
}

/// Says at start where the model calls go: Ollama, where it doesn't answer or hasn't the model; a CLI, where it
/// isn't installed; any other backend, with the models extraction and learning ask.
async fn announce() {
    let Some(l) = configured() else {
        return;
    };
    if l.provider != "ollama" {
        let (ex, learn) = (
            super::Extractor::from_env(),
            super::Extractor::advice_from_env(),
        );
        match ex {
            Ok(Some(ex)) => {
                let learn = match learn {
                    Ok(Some(a)) if a.model() != ex.model() => format!(", {} to learn", a.model()),
                    _ => String::new(),
                };
                match &ex.cli {
                    Some(
                        cli @ (super::command::Cli::Claude(p) | super::command::Cli::Codex(p)),
                    ) if !p.is_file() => {
                        eprintln!(
                            "ampup-memory: model calls go to {}, which isn't installed at {}: extraction waits \
                             for it; {HOW}",
                            cli.name(),
                            p.display()
                        )
                    }
                    Some(cli) => eprintln!(
                        "ampup-memory: every model call runs {} ({}{learn}; at most {} at once)",
                        cli.describe(),
                        ex.model(),
                        super::command::parallel()
                    ),
                    None => eprintln!(
                        "ampup-memory: every model call goes to {} ({}{learn})",
                        ex.backend(),
                        ex.model()
                    ),
                }
            }
            Ok(None) => {}
            Err(e) => eprintln!("ampup-memory: no model: {e:#}"),
        }
        return;
    }
    let base = l.url.clone().unwrap_or_else(|| OLLAMA_URL.into());
    let model = l.model.clone().unwrap_or_else(|| OLLAMA_MODEL.into());
    match ollama_models(&base).await {
        None => eprintln!(
            "ampup-memory: Ollama isn't answering at {base}: extraction waits until it does"
        ),
        Some(m)
            if !m
                .iter()
                .any(|n| *n == model || *n == format!("{model}:latest")) =>
        {
            eprintln!(
                "ampup-memory: Ollama at {base} has no {model}: run `ollama pull {model}`; extraction waits for it"
            )
        }
        Some(_) => eprintln!(
            "ampup-memory: every model call goes to Ollama at {base} ({model}, context {} tokens)",
            ollama_context()
        ),
    }
}

/// A line from the terminal, or None at its end.
fn ask(prompt: &str) -> Result<Option<String>> {
    use std::io::Write;
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
}

/// A line from the terminal that it doesn't echo (a key).
fn ask_hidden(prompt: &str) -> Result<String> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let fd = std::io::stdin().as_raw_fd();
        // SAFETY: termios is plain data, filled by tcgetattr before it is read.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: fd is stdin's, a terminal (checked by the caller); t is a valid termios.
        if unsafe { libc::tcgetattr(fd, &mut t) } == 0 {
            let echo = t;
            t.c_lflag &= !libc::ECHO;
            // SAFETY: as above; the terminal's settings are restored below whatever the read returns.
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &t) };
            let line = ask(prompt);
            // SAFETY: restores what tcgetattr read.
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &echo) };
            eprintln!();
            return Ok(line?.unwrap_or_default());
        }
    }
    Ok(ask(prompt)?.unwrap_or_default())
}
