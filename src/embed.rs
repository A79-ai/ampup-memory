//! Text embeddings behind one interface: [`Provider`] names the backend, [`embed`] turns texts
//! into unit-length vectors, [`dims`] is their width, and `layout_tag` keeps each backend's
//! vectors in their own index. The backend is read once per process from the environment.
//!
//! Backends:
//! - `local`: a fastembed model run in-process (default `Xenova/bge-small-en-v1.5`, 384 dims).
//!   Any model fastembed ships can be named; its files are fetched on first use into
//!   `MEMSTORE_MODEL_DIR` (default `~/.cache/memstore/models`).
//! - `openrouter`: OpenRouter's embeddings API, where one key reaches every vendor's embedding
//!   models (`openai/text-embedding-3-small`, `qwen/qwen3-embedding-8b`,
//!   `google/gemini-embedding-001`, …). OpenRouter does the vendor routing, so the engine
//!   carries no vendor adapters of its own.
//!
//! Environment:
//! - `MEMSTORE_EMBED`: `local` or `openrouter`. Unset: `openrouter` when
//!   `MEMSTORE_EMBED_KEY` is set, else `local`. A bare `OPENROUTER_API_KEY` never switches
//!   the backend on its own (developer machines often carry one); it is the key once
//!   `openrouter` is chosen.
//! - `MEMSTORE_EMBED_MODEL`: the model name (a fastembed model code, or an OpenRouter model id
//!   with its vendor).
//! - `MEMSTORE_EMBED_DIMS`: vector width, for API models that accept one. Required for an API
//!   model the engine doesn't know; the local model's width comes from the model.
//! - `MEMSTORE_EMBED_URL`: the API base URL (default `https://openrouter.ai/api/v1`; a proxy
//!   or any server with the same `/embeddings` shape works). `MEMSTORE_EMBED_KEY`: the
//!   key (or `MEMSTORE_EMBED_KEY_FILE`, a file holding it, for mounted secrets), else
//!   `OPENROUTER_API_KEY`.
//!
//! Vectors from different backends, or models, are not comparable, so a non-default choice
//! gets its own index layout and the next `memstore index` builds the facts and passage
//! indexes there from scratch.

use std::sync::{LazyLock, Mutex};

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt};

pub const DEFAULT_LOCAL_MODEL: &str = "Xenova/bge-small-en-v1.5";
pub const DEFAULT_OPENROUTER_MODEL: &str = "openai/text-embedding-3-small";
pub const DEFAULT_OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
/// OpenRouter's attribution headers, as AmpUp sends them.
const OPENROUTER_REFERER: &str = "https://github.com/A79-ai/ampup-memory";
const OPENROUTER_TITLE: &str = "memstore";
/// A request holds at most this many inputs and this many characters in all (the API's
/// limits are 2,048 inputs and about 300k tokens; characters stand in for tokens).
pub const MAX_INPUTS: usize = 2048;
pub const MAX_CHARS: usize = 300_000;
/// Requests in flight at once during an index build.
const API_CONCURRENCY: usize = 4;
const API_ATTEMPTS: u32 = 5;
/// One input is split into pieces of at most this many bytes (about 6k tokens, under the
/// 8,191-token limit of the OpenAI models), and the pieces' vectors are averaged.
pub const MAX_INPUT_BYTES: usize = 24_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Provider {
    /// A fastembed model run in-process. `code` is its name as fastembed lists it.
    Local {
        model: fastembed::EmbeddingModel,
        code: String,
        dims: i32,
    },
    /// OpenRouter's `/embeddings`. The key is read from the environment at call time
    /// (`MEMSTORE_EMBED_KEY`, else `OPENROUTER_API_KEY`), never held here.
    OpenRouter {
        model: String,
        dims: i32,
        base_url: String,
    },
}

impl Provider {
    /// The provider named by environment-like pairs (see the module doc).
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Provider> {
        let var = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let own_key =
            var("MEMSTORE_EMBED_KEY").is_some() || var("MEMSTORE_EMBED_KEY_FILE").is_some();
        let choice = match var("MEMSTORE_EMBED").map(|c| c.to_ascii_lowercase()) {
            Some(c) => c,
            None if own_key => "openrouter".into(),
            None => "local".into(),
        };
        let model = var("MEMSTORE_EMBED_MODEL");
        let dims = match var("MEMSTORE_EMBED_DIMS") {
            Some(d) => Some(d.parse::<i32>().ok().filter(|d| *d > 0).with_context(|| {
                format!("MEMSTORE_EMBED_DIMS must be a positive integer, not {d:?}")
            })?),
            None => None,
        };
        match choice.as_str() {
            "local" => {
                let code = model.unwrap_or_else(|| DEFAULT_LOCAL_MODEL.into());
                let info = local_model(&code)?;
                anyhow::ensure!(
                    dims.is_none_or(|d| d as usize == info.dim),
                    "MEMSTORE_EMBED_DIMS does not apply to the local model {code} ({} dims)",
                    info.dim
                );
                Ok(Provider::Local {
                    model: info.model.clone(),
                    code: info.model_code.clone(),
                    dims: info.dim as i32,
                })
            }
            "openrouter" => {
                anyhow::ensure!(
                    own_key || var("OPENROUTER_API_KEY").is_some(),
                    "MEMSTORE_EMBED=openrouter needs MEMSTORE_EMBED_KEY, MEMSTORE_EMBED_KEY_FILE or OPENROUTER_API_KEY"
                );
                let model = model.unwrap_or_else(|| DEFAULT_OPENROUTER_MODEL.into());
                let dims = dims.or_else(|| known_dims(&model)).with_context(|| {
                    format!("set MEMSTORE_EMBED_DIMS: the engine doesn't know the width of {model}")
                })?;
                let base_url = var("MEMSTORE_EMBED_URL")
                    .map(|u| u.trim_end_matches('/').to_string())
                    .unwrap_or_else(|| DEFAULT_OPENROUTER_URL.into());
                Ok(Provider::OpenRouter {
                    model,
                    dims,
                    base_url,
                })
            }
            other => {
                anyhow::bail!("MEMSTORE_EMBED must be local or openrouter, not {other:?}")
            }
        }
    }

    pub fn dims(&self) -> i32 {
        match self {
            Provider::Local { dims, .. } | Provider::OpenRouter { dims, .. } => *dims,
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
            Provider::OpenRouter {
                model,
                dims,
                base_url,
            } => format!("openrouter {model} ({dims} dims) at {base_url}"),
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

static PROVIDER: LazyLock<Provider> = LazyLock::new(|| {
    Provider::from_env(|k| std::env::var(k).ok()).unwrap_or_else(|e| {
        eprintln!("embeddings: {e:#}; using the default local model");
        Provider::from_env(|_| None).expect("the default local model is always listed")
    })
});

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
    match provider() {
        p @ Provider::Local { .. } => embed_local(p, texts).await,
        p @ Provider::OpenRouter { .. } => embed_openrouter(p, &api_key()?, texts).await,
    }
}

/// The API key: `MEMSTORE_EMBED_KEY`, the contents of the file `MEMSTORE_EMBED_KEY_FILE` names
/// (mounted secrets), or `OPENROUTER_API_KEY`.
fn api_key() -> Result<String> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    if let Some(k) = var("MEMSTORE_EMBED_KEY") {
        return Ok(k.trim().to_string());
    }
    if let Some(f) = var("MEMSTORE_EMBED_KEY_FILE") {
        return Ok(std::fs::read_to_string(&f)
            .with_context(|| format!("MEMSTORE_EMBED_KEY_FILE {f}"))?
            .trim()
            .to_string());
    }
    var("OPENROUTER_API_KEY")
        .map(|k| k.trim().to_string())
        .context("MEMSTORE_EMBED_KEY, MEMSTORE_EMBED_KEY_FILE or OPENROUTER_API_KEY")
}

/// The local model, loaded once per process.
static EMBEDDER: LazyLock<Mutex<Option<fastembed::TextEmbedding>>> =
    LazyLock::new(Default::default);

async fn embed_local(provider: &Provider, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
    let Provider::Local { model, .. } = provider else {
        anyhow::bail!("not a local provider");
    };
    let model = model.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<Vec<f32>>> {
        let mut m = EMBEDDER.lock().unwrap();
        if m.is_none() {
            let dir = std::env::var("MEMSTORE_MODEL_DIR").unwrap_or_else(|_| {
                format!(
                    "{}/.cache/memstore/models",
                    std::env::var("HOME").unwrap_or_else(|_| ".".into())
                )
            });
            *m = Some(fastembed::TextEmbedding::try_new(
                fastembed::TextInitOptions::new(model)
                    .with_cache_dir(dir.into())
                    .with_show_download_progress(false),
            )?);
        }
        let mut v = m.as_mut().unwrap().embed(&texts, Some(64))?;
        v.iter_mut().for_each(|e| normalize(e));
        Ok(v)
    })
    .await?
}

fn normalize(e: &mut [f32]) {
    let n = e.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
    e.iter_mut().for_each(|x| *x /= n);
}

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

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

/// One vector per text from the vectors of its pieces: the mean of the pieces, unit length.
fn fold_pieces(counts: &[usize], mut vecs: Vec<Vec<f32>>) -> Vec<Vec<f32>> {
    let mut out = Vec::with_capacity(counts.len());
    let mut pieces = vecs.drain(..);
    for &n in counts {
        let mut acc = pieces.next().expect("a vector per piece");
        for _ in 1..n {
            let v = pieces.next().expect("a vector per piece");
            acc.iter_mut().zip(&v).for_each(|(a, b)| *a += b);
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

/// One POST of `body` to `url`, retried with backoff on rate limits, server errors and
/// transport failures. Returns the JSON reply of a success; any other status is an error.
async fn post_json(url: &str, bearer: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
    let mut last = None;
    for attempt in 0..API_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500 << attempt)).await;
        }
        let req = HTTP
            .post(url)
            .bearer_auth(bearer)
            .header("HTTP-Referer", OPENROUTER_REFERER)
            .header("X-Title", OPENROUTER_TITLE)
            .json(body);
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                last = Some(anyhow::Error::from(e).context("OpenRouter embeddings: request"));
                continue;
            }
        };
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        let out: serde_json::Value = resp.json().await.unwrap_or_default();
        if status.is_success() {
            return Ok(out);
        }
        let msg = format!(
            "OpenRouter embeddings: HTTP {status} {}",
            out["error"]["message"]
        );
        anyhow::ensure!(status.as_u16() == 429 || status.is_server_error(), msg);
        if let Some(s) = retry_after {
            tokio::time::sleep(std::time::Duration::from_secs(s.min(60))).await;
        }
        last = Some(anyhow::anyhow!(msg));
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("OpenRouter embeddings: gave up")))
}

fn floats(v: &serde_json::Value) -> Vec<f32> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|x| x.as_f64().unwrap_or_default() as f32)
        .collect()
}

/// `texts` through OpenRouter's embeddings API: long texts in pieces, requests within the
/// input and character budgets, a few requests in flight, replies matched by `index`, every
/// vector checked against the layout width.
pub async fn embed_openrouter(
    provider: &Provider,
    key: &str,
    texts: Vec<String>,
) -> Result<Vec<Vec<f32>>> {
    let Provider::OpenRouter {
        model,
        dims,
        base_url,
    } = provider
    else {
        anyhow::bail!("not an OpenRouter provider");
    };
    let url = format!("{base_url}/embeddings");
    let (counts, inputs): (Vec<usize>, Vec<String>) = texts
        .iter()
        .map(|t| {
            let p = pieces(t, MAX_INPUT_BYTES);
            (p.len(), p.into_iter().map(String::from).collect::<Vec<_>>())
        })
        .fold((vec![], vec![]), |(mut c, mut i), (n, p)| {
            c.push(n);
            i.extend(p);
            (c, i)
        });
    let batches = budget_batches(inputs, MAX_INPUTS, MAX_CHARS);
    let out: Vec<Vec<Vec<f32>>> = futures::stream::iter(batches)
        .map(|batch| {
            let url = url.clone();
            async move {
                let mut body = serde_json::json!({"model": model, "input": batch, "encoding_format": "float"});
                // Only the text-embedding-3 models take a width; the others are always their own.
                if base_model(model).starts_with("text-embedding-3")
                    || Some(*dims) != known_dims(model)
                {
                    body["dimensions"] = (*dims).into();
                }
                let out = post_json(&url, key, &body).await?;
                let data = out["data"]
                    .as_array()
                    .context("OpenRouter embeddings: no data in the reply")?;
                // Replies carry each vector's input index; they need not come back in order.
                let mut vecs: Vec<Option<Vec<f32>>> = vec![None; batch.len()];
                for d in data {
                    let i = d["index"]
                        .as_u64()
                        .context("OpenRouter embeddings: a vector without an index")?
                        as usize;
                    let slot = vecs.get_mut(i).with_context(|| {
                        format!("OpenRouter embeddings: index {i} out of range")
                    })?;
                    *slot = Some(floats(&d["embedding"]));
                }
                let vecs = vecs
                    .into_iter()
                    .map(|v| v.context("OpenRouter embeddings: an input without a vector"))
                    .collect::<Result<Vec<_>>>()?;
                for v in &vecs {
                    anyhow::ensure!(
                        v.len() == *dims as usize,
                        "OpenRouter embeddings: the model returned {} dims, the index expects {dims}; set MEMSTORE_EMBED_DIMS={} and rebuild the index",
                        v.len(),
                        v.len()
                    );
                }
                Ok::<_, anyhow::Error>(vecs)
            }
        })
        .buffered(API_CONCURRENCY)
        .try_collect()
        .await?;
    Ok(fold_pieces(&counts, out.concat()))
}

/// The largest byte index at or below `max` that is a char boundary of `s`.
fn floor_char(s: &str, max: usize) -> usize {
    let mut i = max.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn provider_from_env() {
        let local = Provider::from_env(env(&[])).unwrap();
        assert!(
            matches!(&local, Provider::Local { code, dims: 384, .. } if code == DEFAULT_LOCAL_MODEL)
        );
        assert_eq!(local.layout_tag(), "");
        // Another local model, by code or by enum name, gets its own layout.
        let p = Provider::from_env(env(&[("MEMSTORE_EMBED_MODEL", "bge-base-en-v1.5")])).unwrap();
        assert!(matches!(&p, Provider::Local { dims: 768, .. }));
        assert_eq!(p.layout_tag(), "-local-xenova-bge-base-en-v1-5-768");
        assert!(matches!(
            Provider::from_env(env(&[("MEMSTORE_EMBED_MODEL", "BGESmallENV15Q")])).unwrap(),
            Provider::Local { dims: 384, .. }
        ));
        assert!(Provider::from_env(env(&[("MEMSTORE_EMBED_MODEL", "nope/none")])).is_err());
        assert!(Provider::from_env(env(&[("MEMSTORE_EMBED_DIMS", "512")])).is_err());

        // memstore's own key selects OpenRouter; a bare OPENROUTER_API_KEY does not, and an
        // explicit choice wins over either.
        assert!(matches!(
            Provider::from_env(env(&[("OPENROUTER_API_KEY", "sk-or")])).unwrap(),
            Provider::Local { .. }
        ));
        assert_eq!(
            Provider::from_env(env(&[("MEMSTORE_EMBED_KEY", "sk-or")])).unwrap(),
            Provider::OpenRouter {
                model: DEFAULT_OPENROUTER_MODEL.into(),
                dims: 1536,
                base_url: DEFAULT_OPENROUTER_URL.into()
            }
        );
        assert!(matches!(
            Provider::from_env(env(&[
                ("MEMSTORE_EMBED_KEY", "sk-or"),
                ("MEMSTORE_EMBED", "local")
            ]))
            .unwrap(),
            Provider::Local { .. }
        ));
        let p = Provider::from_env(env(&[
            ("OPENROUTER_API_KEY", "sk-or"),
            ("MEMSTORE_EMBED", "openrouter"),
        ]))
        .unwrap();
        assert_eq!(p.dims(), 1536);
        assert_eq!(
            p.layout_tag(),
            "-openrouter-openai-text-embedding-3-small-1536"
        );
        assert!(Provider::from_env(env(&[("MEMSTORE_EMBED", "openrouter")])).is_err());
        assert!(matches!(
            Provider::from_env(env(&[("MEMSTORE_EMBED_KEY_FILE", "/run/secrets/k")])).unwrap(),
            Provider::OpenRouter { .. }
        ));
        assert!(
            Provider::from_env(env(&[
                ("OPENROUTER_API_KEY", "k"),
                ("MEMSTORE_EMBED", "openai")
            ]))
            .is_err()
        );
        assert!(
            Provider::from_env(env(&[
                ("MEMSTORE_EMBED_KEY", "k"),
                ("MEMSTORE_EMBED_DIMS", "lots")
            ]))
            .is_err()
        );
        // Vendor-prefixed models the engine knows, and one it doesn't.
        let p = Provider::from_env(env(&[
            ("MEMSTORE_EMBED_KEY", "k"),
            ("MEMSTORE_EMBED_MODEL", "qwen/qwen3-embedding-8b"),
        ]))
        .unwrap();
        assert_eq!(p.dims(), 4096);
        assert_eq!(p.layout_tag(), "-openrouter-qwen-qwen3-embedding-8b-4096");
        assert!(
            Provider::from_env(env(&[
                ("MEMSTORE_EMBED_KEY", "k"),
                ("MEMSTORE_EMBED_MODEL", "voyage/voyage-3")
            ]))
            .is_err()
        );
        let p = Provider::from_env(env(&[
            ("MEMSTORE_EMBED_KEY", "k"),
            ("MEMSTORE_EMBED_MODEL", "voyage/voyage-3"),
            ("MEMSTORE_EMBED_DIMS", "1024"),
            ("MEMSTORE_EMBED_URL", "http://localhost:1/v1/"),
        ]))
        .unwrap();
        assert_eq!(
            p,
            Provider::OpenRouter {
                model: "voyage/voyage-3".into(),
                dims: 1024,
                base_url: "http://localhost:1/v1".into()
            }
        );
    }

    /// A stand-in for the API: answers each input with a vector that encodes the input's
    /// position in the request, not unit length, out of order.
    async fn mock_api(dims: usize) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
        use http_body_util::{BodyExt, Full};
        use hyper::body::Bytes;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Default::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let (conn, _) = listener.accept().await.unwrap();
                let log = log.clone();
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            let log = log.clone();
                            async move {
                                let header = |n: &str| {
                                    req.headers()
                                        .get(n)
                                        .and_then(|v| v.to_str().ok().map(String::from))
                                };
                                let (auth, referer, title) = (
                                    header("authorization"),
                                    header("http-referer"),
                                    header("x-title"),
                                );
                                let path = req.uri().path().to_string();
                                let body = req.into_body().collect().await.unwrap().to_bytes();
                                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                                let n = v["input"].as_array().unwrap().len();
                                let data: Vec<_> = (0..n)
                                    .rev()
                                    .map(|i| {
                                        let mut e = vec![0.0; dims];
                                        e[i % dims] = 3.0;
                                        serde_json::json!({"index": i, "embedding": e})
                                    })
                                    .collect();
                                let reply = serde_json::json!({"data": data});
                                log.lock().unwrap().push(serde_json::json!({
                                "path": path, "body": v, "auth": auth, "referer": referer, "title": title}));
                                Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(
                                    Bytes::from(reply.to_string()),
                                )))
                            }
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                        .await;
                });
            }
        });
        (format!("http://{addr}/v1"), seen)
    }

    /// Every vector is unit length and points at its position within its request.
    fn assert_positional(vecs: &[Vec<f32>], request_sizes: &[usize], dims: usize) {
        let mut i = 0;
        for &size in request_sizes {
            for pos in 0..size {
                let v = &vecs[i];
                assert_eq!(v.len(), dims);
                assert!(
                    (v[pos % dims] - 1.0).abs() < 1e-6,
                    "vector {i} is not unit length at position {pos}: {v:?}"
                );
                i += 1;
            }
        }
        assert_eq!(i, vecs.len());
    }

    /// Request sizes as the mock saw them, largest first (requests run a few at a time, so
    /// the mock may see them out of order; the vectors come back in batch order).
    fn seen_sizes(seen: &Mutex<Vec<serde_json::Value>>) -> Vec<usize> {
        let mut sizes: Vec<usize> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|r| r["body"]["input"].as_array().unwrap().len())
            .collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        sizes
    }

    fn openrouter(base_url: &str, model: &str, dims: i32) -> Provider {
        Provider::OpenRouter {
            model: model.into(),
            dims,
            base_url: base_url.into(),
        }
    }

    #[tokio::test]
    async fn batches_by_character_budget_orders_and_normalizes() {
        let (base, seen) = mock_api(8).await;
        let p = openrouter(&base, "openai/text-embedding-3-small", 8);
        // 200 inputs of 2,000 characters: 400k characters, so two requests.
        let texts: Vec<String> = (0..200).map(|i| format!("{i:0>2000}")).collect();
        let vecs = embed_openrouter(&p, "sk-or", texts.clone()).await.unwrap();
        assert_eq!(vecs.len(), 200);
        let sizes: Vec<usize> = budget_batches(texts, MAX_INPUTS, MAX_CHARS)
            .iter()
            .map(Vec::len)
            .collect();
        assert_eq!(sizes.len(), 2);
        assert_eq!(sizes.iter().sum::<usize>(), 200);
        assert!(sizes[0] * 2000 < MAX_CHARS);
        assert_positional(&vecs, &sizes, 8);
        assert_eq!(seen_sizes(&seen), sizes);
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0]["path"], "/v1/embeddings");
        assert_eq!(seen[0]["auth"], "Bearer sk-or");
        assert_eq!(seen[0]["referer"], OPENROUTER_REFERER);
        assert_eq!(seen[0]["title"], OPENROUTER_TITLE);
        assert_eq!(seen[0]["body"]["model"], "openai/text-embedding-3-small");
        assert_eq!(seen[0]["body"]["dimensions"], 8);
    }

    #[tokio::test]
    async fn caps_inputs_per_request_and_sends_no_width_for_fixed_models() {
        let (base, seen) = mock_api(8).await;
        let p = openrouter(&base, "qwen/qwen3-embedding-0.6b", 8);
        let texts: Vec<String> = (0..MAX_INPUTS + 3).map(|i| format!("t{i}")).collect();
        let vecs = embed_openrouter(&p, "k", texts).await.unwrap();
        let sizes = seen_sizes(&seen);
        assert_eq!(sizes, vec![MAX_INPUTS, 3]);
        assert_positional(&vecs, &sizes, 8);
        // 8 is not this model's documented width, so the request asks for it explicitly.
        assert_eq!(seen.lock().unwrap()[0]["body"]["dimensions"], 8);
        let (base, seen) = mock_api(1024).await;
        let p = openrouter(&base, "qwen/qwen3-embedding-0.6b", 1024);
        embed_openrouter(&p, "k", vec!["x".into()]).await.unwrap();
        assert!(seen.lock().unwrap()[0]["body"]["dimensions"].is_null());
    }

    #[tokio::test]
    async fn long_inputs_are_split_and_averaged() {
        let (base, seen) = mock_api(8).await;
        let p = openrouter(&base, "openai/text-embedding-ada-002", 8);
        // One input of 1.25 pieces, then a short one: three API inputs for two texts.
        let long = "x".repeat(MAX_INPUT_BYTES + MAX_INPUT_BYTES / 4);
        let vecs = embed_openrouter(&p, "k", vec![long, "short".into()])
            .await
            .unwrap();
        assert_eq!(seen_sizes(&seen), vec![3]);
        assert_eq!(vecs.len(), 2);
        // Pieces at positions 0 and 1 average to equal weight on both, unit length.
        let r = 0.5f32.sqrt();
        assert!(
            (vecs[0][0] - r).abs() < 1e-6 && (vecs[0][1] - r).abs() < 1e-6,
            "{:?}",
            vecs[0]
        );
        assert!((vecs[1][2] - 1.0).abs() < 1e-6, "{:?}", vecs[1]);
    }

    #[tokio::test]
    async fn width_mismatch_is_an_error() {
        let (base, _) = mock_api(8).await;
        let p = openrouter(&base, "openai/text-embedding-ada-002", 16);
        let err = embed_openrouter(&p, "k", vec!["x".into()])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("returned 8 dims") && err.contains("MEMSTORE_EMBED_DIMS=8"),
            "{err}"
        );
    }

    #[test]
    fn inputs_are_never_empty_and_cut_on_char_boundaries() {
        assert_eq!(pieces("  ", 10), vec![" "]);
        assert_eq!(
            pieces("héllo wörld", 3),
            vec!["hé", "llo", " w", "ör", "ld"]
        );
        assert_eq!(pieces("short", 100), vec!["short"]);
        assert_eq!(
            budget_batches(vec!["aa".into(), "bb".into(), "cc".into()], 10, 5),
            vec![
                vec!["aa".to_string(), "bb".to_string()],
                vec!["cc".to_string()]
            ]
        );
        assert_eq!(budget_batches(vec![], 10, 5), Vec::<Vec<String>>::new());
    }
}
