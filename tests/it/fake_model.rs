//! A fake model for the tests: an OpenAI-compatible `/v1/chat/completions` and Anthropic's `/v1/messages`
//! on a free port, answering each prompt by the first key it contains.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};

/// What the fake model answers for a text containing a key, and how often it was asked.
#[derive(Default)]
pub(crate) struct Model {
    pub replies: Vec<(&'static str, Value)>,
    /// Texts containing a key are answered with its text as is (a model's prose, not JSON).
    pub raw: Vec<(&'static str, String)>,
    /// Texts containing both keys are answered with the text as is, before `raw` (asked counts the first key).
    pub both: Vec<(&'static str, &'static str, String)>,
    /// Texts containing this key fail once with a 500, then succeed.
    pub flaky: Option<&'static str>,
    /// Texts containing a key always fail with its status.
    pub fails: Vec<(&'static str, u16)>,
    pub asked: HashMap<&'static str, usize>,
    /// Every prompt, as sent.
    pub prompts: Vec<String>,
    /// Requests refused for carrying a temperature the model doesn't take.
    pub temperature_refused: usize,
    /// Replies say the model stopped on its own (`finish_reason`, `stop_reason`), as a real API's do, so the
    /// model-call cache keeps them. Off, a reply says nothing of it, and nothing is kept.
    pub finished: bool,
}

impl Model {
    pub fn asked(m: &Mutex<Model>, key: &str) -> usize {
        m.lock().unwrap().asked.get(key).copied().unwrap_or(0)
    }
}

/// An OpenAI-compatible `/v1/chat/completions` (and Anthropic's `/v1/messages`) on a free port.
pub(crate) async fn fake_model(model: Arc<Mutex<Model>>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let model = model.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                    let model = model.clone();
                    async move {
                        let anthropic = req.uri().path().ends_with("/messages");
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        // As OpenAI does: its reasoning models take only the default temperature. And as
                        // Anthropic does: its newest models take none at all.
                        let name = v["model"].as_str().unwrap_or_default();
                        let refused = if anthropic {
                            name.starts_with("claude-haiku-5") && v.get("temperature").is_some()
                        } else {
                            name.starts_with("gpt-5")
                                && v.get("temperature").is_some_and(|t| t != 1)
                        };
                        if refused {
                            model.lock().unwrap().temperature_refused += 1;
                            let error = if anthropic {
                                json!({"type": "error", "error": {"type": "invalid_request_error", "message": "`temperature` is deprecated for this model."}})
                            } else {
                                json!({"error": {"message": "Unsupported value: 'temperature' does not support 0 with this model. Only the default (1) value is supported.", "type": "invalid_request_error", "param": "temperature", "code": "unsupported_value"}})
                            };
                            return Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(400)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(error.to_string())))
                                    .unwrap(),
                            );
                        }
                        let prompt = v["messages"][0]["content"].as_str().unwrap().to_string();
                        let mut m = model.lock().unwrap();
                        m.prompts.push(prompt.clone());
                        let failing = m.fails.iter().find(|(k, _)| prompt.contains(k)).copied();
                        if let Some((key, _)) = failing {
                            *m.asked.entry(key).or_default() += 1;
                        }
                        let hit = m.replies.iter().find(|(k, _)| prompt.contains(k)).cloned();
                        // A JSON reply's key wins over a raw one's.
                        let raw = match hit {
                            Some(_) => None,
                            None => m
                                .both
                                .iter()
                                .find(|(a, b, _)| prompt.contains(a) && prompt.contains(b))
                                .map(|(a, _, t)| (*a, t.clone()))
                                .or_else(|| {
                                    m.raw.iter().find(|(k, _)| prompt.contains(k)).cloned()
                                }),
                        };
                        if let Some((key, _)) = &raw {
                            *m.asked.entry(key).or_default() += 1;
                        }
                        let (status, rows) = match (failing, hit) {
                            (Some((_, status)), _) => (status, json!({})),
                            (None, hit) => match hit {
                                Some((key, rows)) => {
                                    let n = {
                                        let n = m.asked.entry(key).or_default();
                                        *n += 1;
                                        *n
                                    };
                                    match m.flaky {
                                        Some(f) if f == key && n == 1 => (500, json!({})),
                                        _ => (200, rows),
                                    }
                                }
                                None => (200, json!({"rows": []})),
                            },
                        };
                        // The model wraps its JSON in prose, as models do.
                        let content = match raw {
                            Some((_, text)) => text,
                            None => format!("Here you go:\n```json\n{rows}\n```"),
                        };
                        // Every reply says what it cost, as both APIs do.
                        let mut reply = if anthropic {
                            json!({"content": [{"type": "text", "text": content}],
                                   "usage": {"input_tokens": 1000, "output_tokens": 50}})
                        } else {
                            json!({"choices": [{"message": {"role": "assistant", "content": content}}],
                                   "usage": {"prompt_tokens": 1000, "completion_tokens": 50}})
                        };
                        if m.finished {
                            if anthropic {
                                reply["stop_reason"] = json!("end_turn");
                            } else {
                                reply["choices"][0]["finish_reason"] = json!("stop");
                            }
                        }
                        Ok::<_, hyper::Error>(
                            Response::builder()
                                .status(status)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(reply.to_string())))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    port
}
