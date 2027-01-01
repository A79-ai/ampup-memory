//! Text embeddings behind one interface: [`Provider`] names the backend, [`embed`] turns texts
//! into unit-length vectors, [`dims`] is their width, and `layout_tag` keeps each backend's
//! vectors in their own index. The backend is read once per process from the environment.
//!
//! Backends:
//! - `local`: a fastembed model run in-process (default `Xenova/bge-small-en-v1.5`, 384 dims).
//!   Any model fastembed ships can be named; its files (about 130 MB for the default) are fetched
//!   from Hugging Face (`HF_ENDPOINT`, default huggingface.co) on first use into [`model_dir`], on a task of its own
//!   while searches rank by keyword alone ([`fetch_pending`]),
//!   (`AMPUP_MEMORY_MODEL_DIR`, default `~/.cache/memstore/models`), and load from there with no
//!   network after. `ampup-memory embed warmup` fetches them ahead of time. With `HF_HUB_OFFLINE=1`
//!   nothing is fetched. A model that can't load (not fetched yet, and no network) isn't tried
//!   again for [`LOAD_REST`]: until it loads, searches rank by keyword alone.
//! - `openai`: OpenAI's embeddings API (default `text-embedding-3-small`, 1,536 dims), or any
//!   server with its `/embeddings` shape.
//! - `openrouter`: OpenRouter's embeddings API, where one key reaches every vendor's embedding
//!   models (default `qwen/qwen3-embedding-8b`, 4,096 dims; `openai/text-embedding-3-small`,
//!   `google/gemini-embedding-001`, …). OpenRouter does the vendor routing, so the engine
//!   carries no vendor adapters of its own.
//!
//! Environment:
//! - `AMPUP_MEMORY_EMBED`: `local`, `openai`, `openrouter` or `off`. `off`: nothing is embedded and searches rank by
//!   keyword alone, with no model loaded or fetched and no API called, whatever keys are set ([`off`]). Unset:
//!   `openai` when an embeddings key of its own is set (`AMPUP_MEMORY_EMBED_KEY` or
//!   `AMPUP_MEMORY_EMBED_KEY_FILE`), else `openrouter` when `OPENROUTER_API_KEY` is (the default, as for
//!   extraction: the local model is slow to index with on a few CPUs), else `openai` with `OPENAI_API_KEY`, else
//!   `local`. A deployment's control plane can name it (`crate::agent`'s `embedding`). `cargo test` and `cargo run` pin
//!   `local` (`.cargo/config.toml`), so the test suite never calls an API, whatever keys the
//!   machine carries.
//! - `AMPUP_MEMORY_EMBED_MODEL`: the model name (a fastembed model code, an OpenAI model id, or an
//!   OpenRouter model id with its vendor).
//! - `AMPUP_MEMORY_EMBED_DIMS`: vector width, for API models that accept one. Required for an API
//!   model the engine doesn't know; the local model's width comes from the model.
//! - `AMPUP_MEMORY_EMBED_URL`: the API base URL (default `https://api.openai.com/v1` for `openai`,
//!   `https://openrouter.ai/api/v1` for `openrouter`; a proxy or any server with the same
//!   `/embeddings` shape works). `AMPUP_MEMORY_EMBED_KEY`: the key (or `AMPUP_MEMORY_EMBED_KEY_FILE`,
//!   a file holding it, for mounted secrets), else `OPENAI_API_KEY` or `OPENROUTER_API_KEY`.
//!
//! Vectors from different backends, or models, are not comparable, so a non-default choice
//! gets its own index layout and the next `memstore index` builds the facts and passage
//! indexes there from scratch.

use std::sync::LazyLock;

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt};

use crate::settings;

pub const DEFAULT_LOCAL_MODEL: &str = "Xenova/bge-small-en-v1.5";
pub const DEFAULT_OPENAI_MODEL: &str = "text-embedding-3-small";
pub const DEFAULT_OPENAI_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_OPENROUTER_MODEL: &str = "qwen/qwen3-embedding-8b";
pub const DEFAULT_OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
/// A request holds at most this many inputs and this many characters in all (the API's
/// limits are 2,048 inputs and about 300k tokens; characters stand in for tokens).
pub const MAX_INPUTS: usize = 2048;
pub const MAX_CHARS: usize = 300_000;
/// Requests in flight at once during an index build.
const API_CONCURRENCY: usize = 4;
const API_ATTEMPTS: u32 = 5;
/// Inside [`patient`] (an index update), how long one request keeps waiting out rate limits (HTTP 429) in all before
/// it gives up. A tokens-per-minute limit refuses requests for as long as the work in flight goes over it, far longer
/// than [`API_ATTEMPTS`] backoffs (15 s), and a request that gives up fails its scope's whole update.
const RATE_LIMIT_PATIENCE: std::time::Duration = std::time::Duration::from_secs(15 * 60);
/// The longest one of those waits lasts, unless the API's `Retry-After` asks for longer (up to a minute).
const RATE_LIMIT_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(30);
/// Characters in one request to Qwen3 Embedding, rather than [`MAX_CHARS`]. Its hosts on OpenRouter limit tokens per
/// minute (Nebius refused the first Qwen index rebuild's four full requests in flight): a request takes all its tokens
/// from the minute's allowance at once, so a smaller one waits less for room and is less to send again.
const QWEN3_REQUEST_CHARS: usize = 100_000;
/// One input is split into pieces of at most this many bytes when the model's own limit isn't known (about 6k
/// tokens, under the 8,191-token limit of the OpenAI models), and the pieces' vectors are averaged, each weighted by
/// its length. A model the engine knows takes pieces sized to its limit ([`Provider::input_bytes`]).
pub const MAX_INPUT_BYTES: usize = 24_000;
/// Bytes allowed per token of a model's input limit: 24,000 bytes for 8,191 tokens, so most text fits whole. Text
/// that tokenizes more densely (diffs, JSON, ids, hashes) is cut where the API refuses it ([`embed_batch`]).
const BYTES_PER_TOKEN: usize = 3;
/// The local models' inputs are cut at 512 tokens; a piece of this many bytes is about that much prose.
const LOCAL_INPUT_BYTES: usize = 1_500;
/// A piece of at most this many bytes isn't cut again when the API refuses it as too long ([`embed_batch`]); also the
/// least `AMPUP_MEMORY_EMBED_INPUT_BYTES` takes.
const MIN_INPUT_BYTES: usize = crate::settings::MIN_EMBED_INPUT_BYTES;
/// Qwen3's embedding models were trained with a one-line task before each query and nothing before a document;
/// their makers measure 1-5% worse retrieval without it. Only queries get it ([`query_text`]).
const QWEN3_QUERY_TASK: &str = "Given a question about a team's work, retrieve the messages, documents and records that answer it";

#[derive(Debug, Clone, PartialEq)]
pub enum Provider {
    /// A fastembed model run in-process. `code` is its name as fastembed lists it.
    Local {
        model: fastembed::EmbeddingModel,
        code: String,
        dims: i32,
    },
    /// OpenAI's `/embeddings`, or a server with its shape. The key is read from the environment
    /// at call time (`AMPUP_MEMORY_EMBED_KEY`, else `OPENAI_API_KEY`), never held here.
    OpenAI {
        model: String,
        dims: i32,
        base_url: String,
    },
    /// OpenRouter's `/embeddings`. The key is read from the environment at call time
    /// (`AMPUP_MEMORY_EMBED_KEY`, else `OPENROUTER_API_KEY`), never held here.
    OpenRouter {
        model: String,
        dims: i32,
        base_url: String,
    },
}

impl Provider {
    /// The provider the settings name (see the module doc).
    fn from_env() -> Result<Provider> {
        let key = |k: &str| std::env::var(k).is_ok_and(|v| !v.trim().is_empty());
        let own_key =
            settings::EMBED_KEY.given().is_some() || settings::EMBED_KEY_FILE.given().is_some();
        let api = match settings::EMBED.given() {
            // Nothing embedded ([`off`]); the default local model's width and layout, never an API's, whatever
            // keys are set.
            Some("off") => "local",
            Some(c) => c,
            None if own_key => "openai",
            None if key("OPENROUTER_API_KEY") => "openrouter",
            None if key("OPENAI_API_KEY") => "openai",
            None => "local",
        };
        let model = settings::EMBED_MODEL.given();
        let dims = settings::EMBED_DIMS.given();
        if api == "local" {
            let code = model.unwrap_or_else(|| DEFAULT_LOCAL_MODEL.into());
            return Provider::local(&code, dims);
        }
        let (key_var, default_model, default_url) = match api {
            "openai" => ("OPENAI_API_KEY", DEFAULT_OPENAI_MODEL, DEFAULT_OPENAI_URL),
            _ => (
                "OPENROUTER_API_KEY",
                DEFAULT_OPENROUTER_MODEL,
                DEFAULT_OPENROUTER_URL,
            ),
        };
        anyhow::ensure!(
            own_key || key(key_var),
            "AMPUP_MEMORY_EMBED={api} needs AMPUP_MEMORY_EMBED_KEY, AMPUP_MEMORY_EMBED_KEY_FILE or {key_var}"
        );
        let model = model.unwrap_or_else(|| default_model.into());
        let dims = dims.or_else(|| known_dims(&model)).with_context(|| {
            format!("set AMPUP_MEMORY_EMBED_DIMS: the engine doesn't know the width of {model}")
        })?;
        let base_url = settings::EMBED_URL
            .given()
            .map(|u| u.trim_end_matches('/').to_string())
            .unwrap_or_else(|| default_url.into());
        Ok(match api {
            "openai" => Provider::OpenAI {
                model,
                dims,
                base_url,
            },
            _ => Provider::OpenRouter {
                model,
                dims,
                base_url,
            },
        })
    }

    fn local(code: &str, dims: Option<i32>) -> Result<Provider> {
        let info = local_model(code)?;
        anyhow::ensure!(
            dims.is_none_or(|d| d as usize == info.dim),
            "AMPUP_MEMORY_EMBED_DIMS does not apply to the local model {code} ({} dims)",
            info.dim
        );
        Ok(Provider::Local {
            model: info.model.clone(),
            code: info.model_code.clone(),
            dims: info.dim as i32,
        })
    }

    pub fn dims(&self) -> i32 {
        match self {
            Provider::Local { dims, .. }
            | Provider::OpenAI { dims, .. }
            | Provider::OpenRouter { dims, .. } => *dims,
        }
    }

    /// Appended to the index layout name, so each backend and model's vectors live in their
    /// own index. Empty for the default local model, which keeps existing indexes valid.
    pub fn layout_tag(&self) -> String {
        let (kind, model, dims) = match self {
            Provider::Local { code, dims, .. } if code == DEFAULT_LOCAL_MODEL => {
                return String::new();
            }
            Provider::Local { code, dims, .. } => ("local", code, dims),
            Provider::OpenAI { model, dims, .. } => ("openai", model, dims),
            Provider::OpenRouter { model, dims, .. } => ("openrouter", model, dims),
        };
        let model: String = model
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        format!("-{kind}-{model}-{dims}")
    }

    /// How the provider shows in logs and `memstore embed`.
    pub fn describe(&self) -> String {
        match self {
            Provider::Local { code, dims, .. } => format!("local {code} ({dims} dims)"),
            Provider::OpenAI {
                model,
                dims,
                base_url,
            } => format!("openai {model} ({dims} dims) at {base_url}"),
            Provider::OpenRouter {
                model,
                dims,
                base_url,
            } => format!("openrouter {model} ({dims} dims) at {base_url}"),
        }
    }

    /// The most bytes one input may hold before it is cut into pieces whose vectors are averaged:
    /// `AMPUP_MEMORY_EMBED_INPUT_BYTES` when set, else the model's input limit in tokens at [`BYTES_PER_TOKEN`] (a
    /// whole one-hour meeting, about 54,000 characters, is one input to Qwen3 Embedding, and about three to
    /// text-embedding-3-small), else [`MAX_INPUT_BYTES`]. A local model's is [`LOCAL_INPUT_BYTES`].
    pub fn input_bytes(&self) -> usize {
        static SET: LazyLock<Option<usize>> =
            LazyLock::new(|| crate::settings::EMBED_INPUT_BYTES.given());
        if let Some(n) = *SET {
            return n;
        }
        match self {
            Provider::Local { .. } => LOCAL_INPUT_BYTES,
            Provider::OpenAI { model, .. } | Provider::OpenRouter { model, .. } => {
                known_input_tokens(model).map_or(MAX_INPUT_BYTES, |t| t * BYTES_PER_TOKEN)
            }
        }
    }

    /// The most characters one request to the API holds: [`QWEN3_REQUEST_CHARS`] for Qwen3 Embedding, else
    /// [`MAX_CHARS`]. Never less than one input ([`Self::input_bytes`]), which is sent alone when it is bigger.
    pub fn request_chars(&self) -> usize {
        match self {
            Provider::OpenAI { model, .. } | Provider::OpenRouter { model, .. }
                if base_model(model).starts_with("qwen3-embedding") =>
            {
                QWEN3_REQUEST_CHARS
            }
            _ => MAX_CHARS,
        }
    }

    /// A search's text as this model embeds a query: with Qwen3's task line before it ([`QWEN3_QUERY_TASK`]), as
    /// is for every other model. Stored texts are embedded as they are.
    pub fn query_text<'a>(&self, text: &'a str) -> std::borrow::Cow<'a, str> {
        match self {
            Provider::OpenAI { model, .. } | Provider::OpenRouter { model, .. }
                if base_model(model).starts_with("qwen3-embedding") =>
            {
                format!("Instruct: {QWEN3_QUERY_TASK}\nQuery:{text}").into()
            }
            _ => text.into(),
        }
    }

    /// The cosine similarity below which a text's nearest stored text is no more than what an unrelated text
    /// reaches with this model: each model spreads unrelated texts over its own range. Measured over a sales
    /// memory with nonsense queries (best hit) against paraphrased ones: the default local model put nonsense at
    /// 0.47-0.56 and paraphrases' best hits at 0.56-0.67; OpenAI's text-embedding-3-small put nonsense at
    /// 0.32-0.39 and paraphrases at 0.42-0.74. Other models take 0.5 until measured.
    pub fn unrelated_similarity(&self) -> f32 {
        match self {
            Provider::Local { code, .. } if code == DEFAULT_LOCAL_MODEL => 0.6,
            _ => 0.5,
        }
    }
}

/// The fastembed model named `code`: its listed model code (`Xenova/bge-small-en-v1.5`), that
/// code without its organisation (`bge-small-en-v1.5`), or the enum's own name
/// (`BGESmallENV15Q`), case-insensitively. The first listing wins where codes repeat.
fn local_model(code: &str) -> Result<fastembed::ModelInfo<fastembed::EmbeddingModel>> {
    let models = fastembed::TextEmbedding::list_supported_models();
    models
        .iter()
        .find(|m| {
            m.model_code.eq_ignore_ascii_case(code)
                || m.model_code
                    .rsplit('/')
                    .next()
                    .is_some_and(|c| c.eq_ignore_ascii_case(code))
                || format!("{:?}", m.model).eq_ignore_ascii_case(code)
        })
        .cloned()
        .with_context(|| {
            let codes: Vec<&str> = models.iter().map(|m| m.model_code.as_str()).collect();
            format!(
                "unknown local embedding model {code:?}; fastembed ships: {}",
                codes.join(", ")
            )
        })
}

/// The model's name without its vendor (`openai/text-embedding-3-small`).
fn base_model(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

/// The documented width of the API models the engine knows.
fn known_dims(model: &str) -> Option<i32> {
    Some(match base_model(model) {
        "text-embedding-3-small" | "text-embedding-ada-002" => 1536,
        "text-embedding-3-large" | "gemini-embedding-001" => 3072,
        "qwen3-embedding-8b" => 4096,
        "qwen3-embedding-4b" => 2560,
        "qwen3-embedding-0.6b" | "mistral-embed" => 1024,
        _ => return None,
    })
}

/// The documented input limit, in tokens, of the API models the engine knows.
fn known_input_tokens(model: &str) -> Option<usize> {
    Some(match base_model(model) {
        "text-embedding-3-small" | "text-embedding-3-large" | "text-embedding-ada-002" => 8_191,
        "qwen3-embedding-8b" | "qwen3-embedding-4b" | "qwen3-embedding-0.6b" => 32_000,
        "mistral-embed" => 8_192,
        "gemini-embedding-001" => 2_048,
        _ => return None,
    })
}

static PROVIDER: LazyLock<Provider> = LazyLock::new(|| {
    Provider::from_env().unwrap_or_else(|e| {
        eprintln!("embeddings: {e:#}; using the default local model");
        Provider::local(DEFAULT_LOCAL_MODEL, None)
            .expect("the default local model is always listed")
    })
});

/// `AMPUP_MEMORY_EMBED=off`: nothing is embedded, so searches rank by keyword alone. No model is loaded or fetched
/// (nor ONNX Runtime), and no embeddings API is called, whatever keys are set: a memory that never leaves the
/// machine and needs nothing past its own binary.
pub fn off() -> bool {
    static OFF: LazyLock<bool> = LazyLock::new(|| settings::EMBED.given() == Some("off"));
    *OFF
}

/// Why nothing is embedded where [`off`] says so.
pub const OFF_WHY: &str = "off by AMPUP_MEMORY_EMBED";

/// The process's embedding provider, read from the environment on first use.
pub fn provider() -> &'static Provider {
    &PROVIDER
}

/// Embedding width of the process's provider.
pub fn dims() -> i32 {
    provider().dims()
}

/// Unit-length embeddings of `texts`, in order, from the process's provider.
pub async fn embed(texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Ok(vec![]);
    }
    if off() {
        anyhow::bail!("{OFF_WHY}");
    }
    match provider() {
        p @ Provider::Local { .. } => embed_local(p, texts).await,
        p @ (Provider::OpenAI { .. } | Provider::OpenRouter { .. }) => {
            embed_api(p, &api_key(p)?, texts).await
        }
    }
}

/// The API key: `AMPUP_MEMORY_EMBED_KEY`, the contents of the file `AMPUP_MEMORY_EMBED_KEY_FILE` names
/// (mounted secrets), or the provider's own variable (`OPENAI_API_KEY`, `OPENROUTER_API_KEY`).
fn api_key(provider: &Provider) -> Result<String> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    if let Some(k) = settings::EMBED_KEY.given() {
        return Ok(k);
    }
    if let Some(f) = settings::EMBED_KEY_FILE.given() {
        return Ok(std::fs::read_to_string(&f)
            .with_context(|| format!("AMPUP_MEMORY_EMBED_KEY_FILE {f}"))?
            .trim()
            .to_string());
    }
    let own = match provider {
        Provider::OpenAI { .. } => "OPENAI_API_KEY",
        _ => "OPENROUTER_API_KEY",
    };
    var(own)
        .map(|k| k.trim().to_string())
        .with_context(|| format!("AMPUP_MEMORY_EMBED_KEY, AMPUP_MEMORY_EMBED_KEY_FILE or {own}"))
}

/// The local model, loaded once per process, for index updates' batches.
static EMBEDDER: LazyLock<parking_lot::Mutex<Option<fastembed::TextEmbedding>>> =
    LazyLock::new(Default::default);
/// A second copy for searches' own few texts (a query): an index update embedding thousands of passages
/// holds the first for a slice at a time, and a query waiting behind each slice took ~0.8 s.
static QUERY_EMBEDDER: LazyLock<parking_lot::Mutex<Option<fastembed::TextEmbedding>>> =
    LazyLock::new(Default::default);
/// At most this many texts embed on [`QUERY_EMBEDDER`].
const QUERY_TEXTS: usize = 4;

/// Texts embedded per hold of the local model. Index updates embed thousands at a time; holding the
/// model for one slice and handing it on fairly means a search embedding its query waits for at most
/// one slice, not for the whole batch.
const EMBED_SLICE: usize = 32;

async fn embed_local(provider: &Provider, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
    let Provider::Local { model, .. } = provider else {
        anyhow::bail!("not a local provider");
    };
    let model = model.clone();
    let which = if texts.len() <= QUERY_TEXTS {
        &QUERY_EMBEDDER
    } else {
        &EMBEDDER
    };
    // A text longer than the model reads (an episode indexed whole) is embedded in pieces, averaged by length, as
    // an API's are: the model would read only its first 512 tokens.
    let max_bytes = provider.input_bytes();
    let (counts, texts) = split_into_pieces(&texts, max_bytes);
    // The batch runs on a blocking thread, which nothing can stop from outside: dropping this future (an index
    // update given up, or the runtime shutting down on SIGTERM) only stops waiting for it, and the runtime waits
    // for blocking threads before the process can exit. So the thread looks between slices whether anyone still
    // wants the vectors, and stops if not: a server on a fresh corpus, embedding thousands of passages, exits on
    // SIGTERM within a slice instead of after the whole batch.
    let wanted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let _unwanted_when_dropped = Unwanted(wanted.clone());
    tokio::task::spawn_blocking(move || -> Result<Vec<Vec<f32>>> {
        let mut v = Vec::with_capacity(texts.len());
        for slice in texts.chunks(EMBED_SLICE) {
            if !wanted.load(std::sync::atomic::Ordering::Relaxed) {
                anyhow::bail!("embedding stopped: no one is waiting for it");
            }
            let mut m = which.lock();
            if m.is_none() {
                *m = Some(load_local(&model)?);
            }
            v.extend(m.as_mut().unwrap().embed(slice, Some(EMBED_SLICE))?);
            // To whoever is waiting (a search's query, say), not back to this batch's next slice.
            parking_lot::MutexGuard::unlock_fair(m);
        }
        v.iter_mut().for_each(|e| normalize(e));
        Ok(fold_pieces(&counts, v))
    })
    .await
    .map_err(crate::crash::stopped)?
}

/// Each text as [`pieces`] of at most `max_bytes`, all in one list, and how many pieces each text became:
/// (lengths of each text's pieces, the pieces).
fn split_into_pieces(texts: &[String], max_bytes: usize) -> (Vec<Vec<usize>>, Vec<String>) {
    let mut counts = Vec::with_capacity(texts.len());
    let mut out = Vec::with_capacity(texts.len());
    for t in texts {
        let p = pieces(t, max_bytes);
        counts.push(p.iter().map(|s| s.len()).collect());
        out.extend(p.into_iter().map(String::from));
    }
    (counts, out)
}

/// Where the local model's files are kept: `HF_HOME` where it is set (fastembed reads it first), else
/// `AMPUP_MEMORY_MODEL_DIR`, else `~/.cache/memstore/models`.
pub fn model_dir() -> std::path::PathBuf {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    var("HF_HOME")
        .or_else(|| settings::MODEL_DIR.given())
        .unwrap_or_else(|| {
            format!(
                "{}/.cache/memstore/models",
                var("HOME").unwrap_or_else(|| ".".into())
            )
        })
        .into()
}

/// Whether every file the process's local model loads from is in [`model_dir`], so it loads with no network.
/// None where embeddings come from an API.
pub fn model_cached() -> Option<bool> {
    let Provider::Local { code, .. } = provider() else {
        return None;
    };
    let info = local_model(code).ok()?;
    // Hugging Face's cache: `models--<org>--<name>/refs/main` names the snapshot that holds the files.
    let repo = model_dir().join(format!("models--{}", info.model_code.replace('/', "--")));
    let Ok(rev) = std::fs::read_to_string(repo.join("refs/main")) else {
        return Some(false);
    };
    let snapshot = repo.join("snapshots").join(rev.trim());
    let tokenizer = [
        "tokenizer.json",
        "config.json",
        "special_tokens_map.json",
        "tokenizer_config.json",
    ];
    Some(
        std::iter::once(info.model_file.as_str())
            .chain(info.additional_files.iter().map(String::as_str))
            .chain(tokenizer)
            .all(|f| snapshot.join(f).is_file()),
    )
}

/// What the local model's files are, where they are, and whether they're there yet, for a server's first lines.
/// None where embeddings come from an API.
pub fn model_status() -> Option<String> {
    if off() {
        return Some(format!("{OFF_WHY}: searches rank by keyword alone"));
    }
    let dir = model_dir();
    Some(match model_cached()? {
        true => format!("{}, loaded from {}", provider().describe(), dir.display()),
        false if offline() => format!(
            "{}, not in {} and HF_HUB_OFFLINE is set: searches rank by keyword alone until its files are \
             there (`ampup-memory embed warmup` with a network fetches them)",
            provider().describe(),
            dir.display()
        ),
        false => format!(
            "{}, not in {} yet: fetched from {} on first use (about 130 MB for the default; \
             `ampup-memory embed warmup` fetches it now). Until it loads, searches rank by keyword alone",
            provider().describe(),
            dir.display(),
            std::env::var("HF_ENDPOINT").unwrap_or_else(|_| "huggingface.co".into())
        ),
    })
}

/// `HF_HUB_OFFLINE` (`1`, `true`, `yes` or `on`): never fetch a model, as Hugging Face's own tools read it.
fn offline() -> bool {
    std::env::var("HF_HUB_OFFLINE").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// How long a local model that failed to load (not fetched, and no network to fetch it) isn't tried again:
/// every search would otherwise wait on a fetch that fails, and say so.
pub const LOAD_REST: std::time::Duration = std::time::Duration::from_secs(60);
/// When loading the local model last failed, and why.
static LOAD_FAILED: LazyLock<parking_lot::Mutex<Option<(std::time::Instant, String)>>> =
    LazyLock::new(Default::default);

/// Why the local model last failed to load, and how long ago: None before it was tried and once it loads.
pub fn last_failure() -> Option<(std::time::Duration, String)> {
    LOAD_FAILED
        .lock()
        .as_ref()
        .map(|(at, why)| (at.elapsed(), why.clone()))
}

/// Whether the process's embedder is ready, for `/doctor`: `ok` once searches can rank by meaning, `keyword_only`
/// while they can't (the local model failed to load, or isn't there and `HF_HUB_OFFLINE` says not to fetch it),
/// and `why` where it isn't ready.
pub struct Readiness {
    pub ok: bool,
    pub keyword_only: bool,
    pub why: Option<String>,
}

/// The local model's [`Readiness`]; ready for an API, whose failures the searches see ([`super::embeddings`]).
pub fn readiness() -> Readiness {
    if off() {
        return Readiness {
            ok: false,
            keyword_only: true,
            why: Some(OFF_WHY.into()),
        };
    }
    if let Some((ago, why)) = last_failure() {
        return Readiness {
            ok: false,
            keyword_only: true,
            why: Some(format!("{why} ({} s ago)", ago.as_secs())),
        };
    }
    match model_cached() {
        // Not fetched yet: offline it never will be; online the first search starts fetching it, and searches rank
        // by keyword alone until it's loaded ([`fetch_pending`]).
        Some(false) => Readiness {
            ok: false,
            keyword_only: true,
            why: model_status(),
        },
        _ => Readiness {
            ok: true,
            keyword_only: false,
            why: None,
        },
    }
}

/// Whether this process has loaded the local model once: from then on it is on disk, and [`fetch_pending`] needn't
/// look.
static LOADED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the local model's files still have to be fetched before anything can embed (about 130 MB for the default,
/// which took a minute on a laptop): a search ranks by keyword alone meanwhile, rather than wait on the fetch
/// ([`super::embed_query`]). False for an API, once the model loaded, and with `HF_HUB_OFFLINE` (no fetch comes: a
/// load fails at once, and says why).
pub fn fetch_pending() -> bool {
    matches!(provider(), Provider::Local { .. })
        && !off()
        && !LOADED.load(std::sync::atomic::Ordering::Relaxed)
        && !offline()
        && model_cached() == Some(false)
}

/// The local model, from [`model_dir`], fetched there first if it isn't (unless `HF_HUB_OFFLINE` says not to).
fn load_local(model: &fastembed::EmbeddingModel) -> Result<fastembed::TextEmbedding> {
    if let Some((at, why)) = &*LOAD_FAILED.lock()
        && at.elapsed() < LOAD_REST
    {
        anyhow::bail!(
            "{why} ({} s ago; tried again after {} s)",
            at.elapsed().as_secs(),
            LOAD_REST.as_secs()
        );
    }
    let failed = |why: String| {
        *LOAD_FAILED.lock() = Some((std::time::Instant::now(), why.clone()));
        anyhow::anyhow!(why)
    };
    if offline() && model_cached() == Some(false) {
        return Err(failed(format!(
            "the local embedding model isn't in {} and HF_HUB_OFFLINE is set",
            model_dir().display()
        )));
    }
    // The slim build's ONNX Runtime: downloaded on the first local embedding (search/ort_lib.rs).
    #[cfg(feature = "ort-dynamic")]
    super::ort_lib::init(offline()).map_err(|e| failed(format!("{e:#}")))?;
    match fastembed::TextEmbedding::try_new(
        fastembed::TextInitOptions::new(model.clone())
            .with_cache_dir(model_dir())
            .with_show_download_progress(false),
    ) {
        Ok(m) => {
            *LOAD_FAILED.lock() = None;
            LOADED.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(m)
        }
        Err(e) => Err(failed(format!(
            "loading the local embedding model into {} failed: {e:#}",
            model_dir().display()
        ))),
    }
}

/// Clears its flag when dropped: the future that waits for a blocking batch holds one.
struct Unwanted(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for Unwanted {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

fn normalize(e: &mut [f32]) {
    let n = e.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
    e.iter_mut().for_each(|x| *x /= n);
}

/// A request that hears nothing for two minutes has failed, and is tried again as one. With no limit, a reply that never
/// comes would hold up an index round and every one after it.
static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .read_timeout(std::time::Duration::from_secs(120))
        .build()
        .expect("a client with only time limits set")
});

/// `text` as API inputs: never empty (the API refuses that), and in pieces of at most
/// `max_bytes` when it is longer than one input may be. The pieces' vectors are averaged back
/// into one (`fold_pieces`), as AmpUp's embedding client does.
fn pieces(text: &str, max_bytes: usize) -> Vec<&str> {
    if text.trim().is_empty() {
        return vec![" "];
    }
    let mut out = vec![];
    let mut rest = text;
    while !rest.is_empty() {
        let cut = floor_char(rest, max_bytes);
        out.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    out
}

/// One vector per text from the vectors of its pieces (`lengths`: each text's pieces' lengths, in bytes): the mean
/// of the pieces, each weighted by its length, unit length. A short last piece counts for what it holds, not as
/// much as a full one.
fn fold_pieces(lengths: &[Vec<usize>], mut vecs: Vec<Vec<f32>>) -> Vec<Vec<f32>> {
    let mut out = Vec::with_capacity(lengths.len());
    let mut pieces = vecs.drain(..);
    for ls in lengths {
        let mut acc = pieces.next().expect("a vector per piece");
        if ls.len() > 1 {
            let w = ls[0].max(1) as f32;
            acc.iter_mut().for_each(|a| *a *= w);
            for &l in &ls[1..] {
                let v = pieces.next().expect("a vector per piece");
                let w = l.max(1) as f32;
                acc.iter_mut().zip(&v).for_each(|(a, b)| *a += w * b);
            }
        }
        normalize(&mut acc);
        out.push(acc);
    }
    out
}

/// Inputs grouped into requests of at most `max_items` inputs and `max_chars` characters.
fn budget_batches(inputs: Vec<String>, max_items: usize, max_chars: usize) -> Vec<Vec<String>> {
    let mut batches: Vec<Vec<String>> = vec![];
    let (mut batch, mut chars) = (vec![], 0);
    for input in inputs {
        if !batch.is_empty() && (batch.len() >= max_items || chars + input.len() >= max_chars) {
            batches.push(std::mem::take(&mut batch));
            chars = 0;
        }
        chars += input.len();
        batch.push(input);
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

tokio::task_local! {
    /// Set while a search waits on its own embedding ([`quick`]): how long one try may take.
    static QUICK: std::time::Duration;
    /// Set while an index update embeds ([`patient`]).
    static PATIENT: ();
}

/// `f`, with each embedding request it makes to an API waiting out rate limits (HTTP 429) for up to
/// [`RATE_LIMIT_PATIENCE`] without using up its [`API_ATTEMPTS`] tries: what an index update takes
/// ([`super::embed_cache::embed_cached`]), which no one waits on and which fails a scope's whole update when one
/// request gives up. Searches, advice and other requests someone waits on keep the quick retries; inside [`quick`]
/// this does nothing.
pub async fn patient<F: std::future::Future>(f: F) -> F::Output {
    PATIENT.scope((), f).await
}

/// Tries an API embedding gets inside [`quick`]: one, and one quick retry.
pub const QUICK_ATTEMPTS: u32 = 2;

/// Why an embedding inside [`quick`] failed when the API didn't answer in time, was rate limited, failed on its
/// side or couldn't be reached: the next request may well fail the same way. A refusal of the request itself
/// (a 4xx other than 429) isn't one.
#[derive(Debug)]
pub struct Unavailable(pub String);

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unavailable {}

/// `f`, with each embedding request it makes to an API given `per_try` for a try and [`QUICK_ATTEMPTS`] tries, at
/// once and with no wait for a rate limit's `Retry-After`: what a search's query takes, whose caller waits on it
/// and which ranks by keyword alone without it. An index build's requests (thousands of inputs, megabytes of
/// reply) keep their own patience. The local model isn't affected.
pub async fn quick<F: std::future::Future>(per_try: std::time::Duration, f: F) -> F::Output {
    QUICK.scope(per_try, f).await
}

/// One POST of `body` to `url`, retried with backoff on rate limits, server errors (a 200 without vectors too) and
/// transport failures. Returns the JSON reply of a success; any other status is an error.
/// OpenRouter's attribution headers go only to OpenRouter. Inside [`quick`], each try has a deadline and
/// there are fewer of them.
async fn post_json(
    url: &str,
    bearer: &str,
    body: &serde_json::Value,
    label: &str,
    openrouter: bool,
) -> Result<serde_json::Value> {
    let quick = QUICK.try_with(|d| *d).ok();
    let patient = quick.is_none() && PATIENT.try_with(|_| ()).is_ok();
    let tries = quick.map_or(API_ATTEMPTS, |_| QUICK_ATTEMPTS);
    let mut last = None;
    let mut attempt = 0;
    // Inside [`patient`]: the time spent waiting out rate limits, the waits so far, and whether the last try was
    // one (it doesn't use up a try, nor get the backoff below).
    let (mut limited, mut waits, mut waited) = (std::time::Duration::ZERO, 0u32, false);
    while attempt < tries {
        if !std::mem::take(&mut waited) && attempt > 0 && quick.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(500 << attempt)).await;
        }
        attempt += 1;
        crate::silence::moved();
        let mut req = HTTP.post(url).bearer_auth(bearer).json(body);
        if openrouter {
            req = crate::genai_trace::to_openrouter(req);
        }
        let tried = async {
            let resp = req
                .send()
                .await
                .map_err(|e| anyhow::Error::from(e).context(format!("{label}: request")))?;
            let status = resp.status();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
            // A reply holds a vector per input, megabytes of JSON for a full request: a body cut off or
            // unreadable on the way is a transport failure, retried like one, not an empty answer.
            let body = resp.bytes().await.map_err(|e| {
                anyhow::Error::from(e).context(format!("{label}: reading the reply"))
            })?;
            anyhow::Ok((status, retry_after, body))
        };
        let tried = match quick {
            Some(d) => match tokio::time::timeout(d, tried).await {
                Ok(t) => t,
                Err(_) => Err(anyhow::anyhow!("{label}: no reply in {} ms", d.as_millis())),
            },
            None => tried.await,
        };
        let (status, retry_after, body) = match tried {
            Ok(t) => t,
            Err(e) => {
                last = Some(e);
                continue;
            }
        };
        let parsed = serde_json::from_slice::<serde_json::Value>(&body);
        if status.is_success() {
            match parsed {
                Ok(out) if out["data"].is_array() => {
                    crate::silence::moved();
                    return Ok(out);
                }
                // OpenRouter answers 200 when the host it picked failed after the reply had begun, with the error
                // (if any) in the body and no vectors: retried like the server error it is.
                Ok(out) => {
                    last = Some(anyhow::anyhow!(
                        "{label}: HTTP {status} without vectors: {}",
                        out.get("error").unwrap_or(&out)
                    ));
                    continue;
                }
                Err(e) => {
                    last = Some(anyhow::anyhow!(
                        "{label}: an unreadable reply ({} bytes): {e}",
                        body.len()
                    ));
                    continue;
                }
            }
        }
        let out = parsed.unwrap_or_default();
        let msg = format!("{label}: HTTP {status} {}", out["error"]["message"]);
        anyhow::ensure!(status.as_u16() == 429 || status.is_server_error(), msg);
        if status.as_u16() == 429 && patient && limited < RATE_LIMIT_PATIENCE {
            let wait = rate_limit_wait(waits, retry_after);
            if waits == 0 || wait >= RATE_LIMIT_WAIT_MAX {
                eprintln!(
                    "embeddings: rate limited, waiting {} s ({} s waited, {} s at most): {msg}",
                    wait.as_secs(),
                    limited.as_secs(),
                    RATE_LIMIT_PATIENCE.as_secs()
                );
            }
            tokio::time::sleep(wait).await;
            (limited, waits, waited) = (limited + wait, waits + 1, true);
            attempt -= 1;
            last = Some(anyhow::anyhow!(msg));
            continue;
        }
        if let Some(s) = retry_after.filter(|_| quick.is_none()) {
            tokio::time::sleep(std::time::Duration::from_secs(s.min(60))).await;
        }
        last = Some(anyhow::anyhow!(msg));
    }
    let e = last.unwrap_or_else(|| anyhow::anyhow!("{label}: gave up"));
    Err(match quick {
        Some(_) => Unavailable(format!("{e:#}")).into(),
        None => e,
    })
}

/// How long the `waits`-th wait for a rate limit inside [`patient`] lasts: 2 s, doubling to [`RATE_LIMIT_WAIT_MAX`],
/// or the API's `Retry-After` when longer (up to a minute), and up to a quarter more at random, so requests refused
/// together don't all come back together.
fn rate_limit_wait(waits: u32, retry_after: Option<u64>) -> std::time::Duration {
    let backoff = std::time::Duration::from_secs(2 << waits.min(4)).min(RATE_LIMIT_WAIT_MAX);
    let asked = std::time::Duration::from_secs(retry_after.unwrap_or(0).min(60));
    let base = backoff.max(asked);
    base + base.mul_f64(rand::random::<f64>() / 4.0)
}

fn floats(v: &serde_json::Value) -> Vec<f32> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|x| x.as_f64().unwrap_or_default() as f32)
        .collect()
}

/// `texts` through an embeddings API (OpenAI's or OpenRouter's): long texts in pieces sized to the model's input
/// limit ([`Provider::input_bytes`]), requests within the input and character budgets, a few requests in flight,
/// replies matched by `index`, every vector checked against the layout width. The limit is in tokens and pieces are
/// sized in bytes, so a piece of text that tokenizes densely (diffs, JSON, ids, hashes) can pass it: when the API
/// refuses a request as too long, only the piece it refused is cut ([`embed_batch`]), and every other text is
/// embedded as it was.
pub async fn embed_api(
    provider: &Provider,
    key: &str,
    texts: Vec<String>,
) -> Result<Vec<Vec<f32>>> {
    let api = Api::of(provider, key)?;
    let (counts, inputs) = split_into_pieces(&texts, provider.input_bytes());
    let batches = budget_batches(inputs, MAX_INPUTS, provider.request_chars());
    let out: Vec<Vec<Vec<f32>>> = futures::stream::iter(batches)
        .map(|batch| embed_batch(&api, batch))
        .buffered(API_CONCURRENCY)
        .try_collect()
        .await?;
    Ok(fold_pieces(&counts, out.concat()))
}

/// Whether the API refused an input as longer than the model takes. OpenRouter routes Qwen3's embeddings to whichever
/// host it picks, and each says it its own way: `maximum input length` (OpenRouter itself, and DeepInfra past 40,960
/// tokens), `Invalid embedding request (input)` (Nebius and PrimeIntellect), and `The parameter is invalid`
/// (SiliconFlow): 20 KB of hex taken by all three, 40 KB refused by SiliconFlow and PrimeIntellect, 90 KB by every
/// host. OpenAI says `maximum context length`.
fn too_long(e: &anyhow::Error) -> bool {
    let m = format!("{e:#}");
    m.contains("maximum input length")
        || m.contains("maximum context length")
        || m.contains("Invalid embedding request (input)")
        || m.contains("The parameter is invalid")
}

/// The embeddings endpoint and model [`embed_api`] sends to.
struct Api<'a> {
    url: String,
    key: &'a str,
    model: &'a str,
    dims: i32,
    label: &'static str,
    openrouter: bool,
}

impl<'a> Api<'a> {
    fn of(provider: &'a Provider, key: &'a str) -> Result<Self> {
        let (model, dims, base_url, label, openrouter) = match provider {
            Provider::OpenAI {
                model,
                dims,
                base_url,
            } => (model, dims, base_url, "OpenAI embeddings", false),
            Provider::OpenRouter {
                model,
                dims,
                base_url,
            } => (model, dims, base_url, "OpenRouter embeddings", true),
            Provider::Local { .. } => anyhow::bail!("not an API provider"),
        };
        Ok(Self {
            url: format!("{base_url}/embeddings"),
            key,
            model,
            dims: *dims,
            label,
            openrouter,
        })
    }

    /// One request: a vector per input of `batch`, in its order.
    async fn request(&self, batch: &[String]) -> Result<Vec<Vec<f32>>> {
        let (model, dims, label) = (self.model, self.dims, self.label);
        let mut body =
            serde_json::json!({"model": model, "input": batch, "encoding_format": "float"});
        // Only the text-embedding-3 models take a width; the others are always their own.
        if base_model(model).starts_with("text-embedding-3") || Some(dims) != known_dims(model) {
            body["dimensions"] = dims.into();
        }
        let out = post_json(&self.url, self.key, &body, label, self.openrouter).await?;
        // What it cost us, by org. Not the org's model tokens: how often a text is embedded is the engine's
        // doing, not the org's, so an embedding uses up no credits and no model allowance.
        crate::limits::spent(model, &out["usage"]);
        let data = out["data"]
            .as_array()
            .with_context(|| format!("{label}: no data in the reply"))?;
        // Replies carry each vector's input index; they need not come back in order.
        let mut vecs: Vec<Option<Vec<f32>>> = vec![None; batch.len()];
        for d in data {
            let i = d["index"]
                .as_u64()
                .with_context(|| format!("{label}: a vector without an index"))?
                as usize;
            let slot = vecs
                .get_mut(i)
                .with_context(|| format!("{label}: index {i} out of range"))?;
            *slot = Some(floats(&d["embedding"]));
        }
        let vecs = vecs
            .into_iter()
            .map(|v| v.with_context(|| format!("{label}: an input without a vector")))
            .collect::<Result<Vec<_>>>()?;
        for v in &vecs {
            anyhow::ensure!(
                v.len() == dims as usize,
                "{label}: the model returned {} dims, the index expects {dims}; set AMPUP_MEMORY_EMBED_DIMS={} and rebuild the index",
                v.len(),
                v.len()
            );
        }
        Ok(vecs)
    }
}

/// [`Api::request`] for `batch`, cutting only what the API refuses as too long ([`too_long`]): a refused batch is
/// halved and each half sent on its own, so the inputs the model takes go as they are; an input refused on its own is
/// cut in two (at a line or a word, as [`pieces`] cuts) and its vector is its halves' ([`fold_pieces`]), a half cut
/// again if it is refused too. An input of at most [`MIN_INPUT_BYTES`] isn't cut: its refusal is the error.
fn embed_batch<'a>(
    api: &'a Api<'a>,
    mut batch: Vec<String>,
) -> futures::future::BoxFuture<'a, Result<Vec<Vec<f32>>>> {
    Box::pin(async move {
        let refused = match api.request(&batch).await {
            Err(e) if too_long(&e) => e,
            other => return other,
        };
        if batch.len() > 1 {
            let rest = batch.split_off(batch.len() / 2);
            let mut out = embed_batch(api, batch).await?;
            out.extend(embed_batch(api, rest).await?);
            return Ok(out);
        }
        let text = batch.pop().unwrap_or_default();
        if text.len() <= MIN_INPUT_BYTES {
            return Err(refused);
        }
        eprintln!(
            "embeddings: the model refused a piece of {} bytes as too long: cutting it in two",
            text.len()
        );
        let (counts, halves) =
            split_into_pieces(std::slice::from_ref(&text), text.len().div_ceil(2));
        let vecs = embed_batch(api, halves).await?;
        Ok(fold_pieces(&counts, vecs))
    })
}

/// The largest byte index at or below `max` that is a char boundary of `s`.
fn floor_char(s: &str, max: usize) -> usize {
    let mut i = max.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}
