//! Fact extraction inside the engine: an LLM reads committed episodes and the facts it finds are committed
//! with a record of what it read ([`crate::Extraction`]), so every episode is read once per extractor.
//!
//! The prompt and the grounding rule are the GCP ingest's (`deploy/gcp/ingest.sh`): nine kinds of fact a
//! teammate would want remembered, each with a verbatim quote of at least 12 characters that occurs in the
//! text. A fact whose quote isn't in the text is dropped, so a model can't add what the source didn't say.
//!
//! Configured from the environment:
//! - `MEMSTORE_EXTRACT`: `openai` (any OpenAI-compatible chat API: OpenAI, vLLM, Ollama), `openrouter` or
//!   `anthropic`. Unset: no extraction.
//! - `MEMSTORE_EXTRACT_MODEL`: the model (defaults: `gpt-5-mini`, `google/gemini-2.5-flash`,
//!   `claude-haiku-5-5`).
//! - `MEMSTORE_EXTRACT_URL`: the API's base URL (defaults to the vendor's).
//! - `MEMSTORE_EXTRACT_KEY`: the API key; else `OPENAI_API_KEY`, `OPENROUTER_API_KEY` or `ANTHROPIC_API_KEY`.
//!   None is sent when there is none (a local server).

use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Episode, Extraction, Fact, Scope, Store};

/// The kinds of fact extracted, as the GCP ingest names them.
pub const KINDS: [&str; 9] = [
    "decision",
    "issue",
    "owner",
    "how_it_works",
    "how_to_enable",
    "supports",
    "shipped_in",
    "changed_in",
    "requested_by",
];

const PROMPT: &str = "Extract durable facts a teammate would want remembered from this text.

Kinds:
- decision: something decided or proposed, with status
- issue: a problem, bug or risk
- owner: who owns or is doing something
- how_it_works: how a feature or system behaves
- how_to_enable: how to turn something on or configure it (exact flag/setting)
- supports: whether something is supported (yes/no + detail)
- shipped_in / changed_in: where and when something shipped or changed
- requested_by: who asked for something

Rules:
- Only facts the text states outright. No guesses.
- quote = an exact, verbatim span of the text (under 300 chars) supporting the fact.
- feature = the short name of the thing the fact is about.

Reply with JSON only: {\"rows\": [{\"kind\": str, \"feature\": str, \"value\": str, \"quote\": str}]}. Return {\"rows\": []} when there is nothing.

Text:
";

/// Longest text sent in one request; a longer episode is read up to here.
const MAX_TEXT: usize = 60_000;
/// Requests in flight at once.
const PARALLEL: usize = 8;

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .expect("http client")
});

#[derive(Clone, Copy, Debug, PartialEq)]
enum Api {
    OpenAi,
    Anthropic,
}

/// A model behind an API, and the prompt it is given.
#[derive(Clone, Debug)]
pub struct Extractor {
    api: Api,
    url: String,
    key: Option<String>,
    model: String,
}

impl Extractor {
    /// The extractor the environment configures, if any.
    pub fn from_env() -> Result<Option<Self>> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let Some(choice) = var("MEMSTORE_EXTRACT") else {
            return Ok(None);
        };
        let (api, url, model, key_var) = match choice.to_ascii_lowercase().as_str() {
            "openai" => (
                Api::OpenAi,
                "https://api.openai.com/v1",
                "gpt-5-mini",
                "OPENAI_API_KEY",
            ),
            "openrouter" => (
                Api::OpenAi,
                "https://openrouter.ai/api/v1",
                "google/gemini-2.5-flash",
                "OPENROUTER_API_KEY",
            ),
            "anthropic" => (
                Api::Anthropic,
                "https://api.anthropic.com/v1",
                "claude-haiku-5-5",
                "ANTHROPIC_API_KEY",
            ),
            other => bail!("MEMSTORE_EXTRACT is openai, openrouter or anthropic, not {other}"),
        };
        Ok(Some(Self {
            api,
            url: var("MEMSTORE_EXTRACT_URL")
                .unwrap_or_else(|| url.into())
                .trim_end_matches('/')
                .to_string(),
            key: var("MEMSTORE_EXTRACT_KEY").or_else(|| var(key_var)),
            model: var("MEMSTORE_EXTRACT_MODEL").unwrap_or_else(|| model.into()),
        }))
    }

    /// Who extracted: the model and a hash of the prompt. A new prompt or model reads every episode again.
    pub fn id(&self) -> String {
        let h: String = Sha256::digest(PROMPT.as_bytes())
            .iter()
            .take(4)
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("{}@{h}", self.model)
    }

    /// The model's reply to one prompt.
    async fn complete(&self, prompt: &str) -> Result<String> {
        let (url, body) = match self.api {
            Api::OpenAi => (
                format!("{}/chat/completions", self.url),
                json!({"model": self.model, "temperature": 0,
                       "messages": [{"role": "user", "content": prompt}]}),
            ),
            Api::Anthropic => (
                format!("{}/messages", self.url),
                json!({"model": self.model, "max_tokens": 4096, "temperature": 0,
                       "messages": [{"role": "user", "content": prompt}]}),
            ),
        };
        let mut req = HTTP
            .post(&url)
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(k) = &self.key {
            req = match self.api {
                Api::OpenAi => req.bearer_auth(k),
                Api::Anthropic => req
                    .header("x-api-key", k)
                    .header("anthropic-version", "2023-06-01"),
            };
        }
        let res = req.send().await.with_context(|| format!("POST {url}"))?;
        let status = res.status();
        let text = res.text().await?;
        if !status.is_success() {
            bail!(
                "{url}: {status}: {}",
                text.chars().take(300).collect::<String>()
            );
        }
        let v: Value = serde_json::from_str(&text).context("model reply is not JSON")?;
        let content = match self.api {
            Api::OpenAi => &v["choices"][0]["message"]["content"],
            Api::Anthropic => &v["content"][0]["text"],
        };
        content
            .as_str()
            .map(String::from)
            .ok_or_else(|| anyhow::anyhow!("no text in the model's reply"))
    }

    /// The grounded facts in one episode: each cites it, holds from when it happened, and carries its quote.
    pub async fn facts(&self, ep: &Episode) -> Result<Vec<Fact>> {
        let body = String::from_utf8_lossy(&ep.body);
        let text = match body.char_indices().nth(MAX_TEXT) {
            Some((i, _)) => &body[..i],
            None => &body,
        };
        let reply = self.complete(&format!("{PROMPT}{text}")).await?;
        Ok(parse(&reply, text, ep))
    }
}

/// The facts in a model's reply that are grounded in `text`.
fn parse(reply: &str, text: &str, ep: &Episode) -> Vec<Fact> {
    let (Some(a), Some(b)) = (reply.find('{'), reply.rfind('}')) else {
        return vec![];
    };
    let Ok(v) = serde_json::from_str::<Value>(&reply[a..=b]) else {
        return vec![];
    };
    let haystack = squash(text);
    let mut out: Vec<Fact> = vec![];
    for r in v["rows"].as_array().into_iter().flatten() {
        let field = |k: &str| r[k].as_str().unwrap_or_default().trim().to_string();
        let (kind, feature, value, quote) = (
            field("kind"),
            field("feature"),
            field("value"),
            field("quote"),
        );
        let needle = squash(&quote);
        if !KINDS.contains(&kind.as_str())
            || feature.is_empty()
            || value.is_empty()
            || needle.len() < 12
            || !haystack.contains(&needle)
        {
            continue;
        }
        let mut f = Fact::new(&feature.to_lowercase(), &kind, &value).from_episodes(&[ep]);
        f.valid_from = ep.occurred_at;
        f.quote = Some(quote.chars().take(300).collect());
        if !out
            .iter()
            .any(|o| o.entity == f.entity && o.predicate == f.predicate && o.value == f.value)
        {
            out.push(f);
        }
    }
    out
}

/// Lower case, runs of anything but letters and digits as one space: how quotes are matched to the text.
fn squash(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What one run did.
#[derive(Debug, Default, PartialEq)]
pub struct Run {
    /// Episodes read and recorded as extracted.
    pub episodes: usize,
    pub facts: usize,
    /// Episodes the model couldn't be asked about this time; the next run tries them again.
    pub failed: usize,
}

/// Read up to `limit` episodes of `scope` that `ex` hasn't, and commit what it finds, a batch at a time.
pub async fn run(store: &Store, scope: &Scope, ex: &Extractor, limit: usize) -> Result<Run> {
    let id = ex.id();
    let actor = format!("extract:{id}");
    let mut done = Run::default();
    let mut tried = std::collections::HashSet::new();
    while done.episodes + done.failed < limit {
        let want = (limit - done.episodes - done.failed).min(50);
        let todo: Vec<Episode> = store
            .to_extract(scope, &id, want + tried.len())
            .await?
            .into_iter()
            .filter(|e| !tried.contains(&e.episode_id))
            .take(want)
            .collect();
        if todo.is_empty() {
            break;
        }
        tried.extend(todo.iter().map(|e| e.episode_id.clone()));
        let results: Vec<(Episode, Result<Vec<Fact>>)> = futures::stream::iter(todo)
            .map(|ep| async move {
                let r = ex.facts(&ep).await;
                (ep, r)
            })
            .buffer_unordered(PARALLEL)
            .collect()
            .await;
        let (mut facts, mut read) = (vec![], vec![]);
        for (ep, r) in results {
            match r {
                Ok(fs) => {
                    read.push(Extraction {
                        episode_id: ep.episode_id.clone(),
                        extractor: id.clone(),
                        facts: fs.len() as i64,
                    });
                    facts.extend(fs);
                }
                Err(e) => {
                    eprintln!("extract {}: {e:#}", ep.episode_id);
                    done.failed += 1;
                }
            }
        }
        if !read.is_empty() {
            store.commit_extracted(scope, &actor, &facts, &read).await?;
            done.episodes += read.len();
            done.facts += facts.len();
        }
    }
    Ok(done)
}
