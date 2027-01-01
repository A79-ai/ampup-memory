//! A decisions model: one that writes nothing and only picks, with a probability, among answers it is given
//! (OpenAI's `gpt-6-luna` at `POST /v1/decisions`, or TypeSafe's `typesafe/jev-1.13` on OpenRouter at
//! `POST /api/alpha/decisions`). Where the engine has to judge rather than
//! write (is this the same as that, does this replace that, does the text say this), it asks one: an answer is
//! one of the options, never free text to parse, it comes with how sure the model is, and it costs a few
//! thousandths of a chat call. A caller acts only on answers it is sure enough of.
//!
//! `AMPUP_MEMORY_DECIDE` (`openai`, `openrouter` or `off`), `AMPUP_MEMORY_DECIDE_MODEL` (default `gpt-6-luna`, or
//! `typesafe/jev-1.13` on OpenRouter), `AMPUP_MEMORY_DECIDE_URL` (default the vendor's decisions endpoint) and
//! `AMPUP_MEMORY_DECIDE_KEY` (else `OPENAI_API_KEY` or `OPENROUTER_API_KEY`, for the vendor's own address alone).
//! Unset, it is OpenAI's where there is an OpenAI key, else OpenRouter's where there is an OpenRouter key, else off.
//! Where `AMPUP_MEMORY_LLM` (or a choice `serve --local` saved in `llm.json`) runs every model, it follows that choice
//! and no other key in the environment: OpenAI's decisions model where the choice is OpenAI's own API, OpenRouter's
//! where it is OpenRouter, each with the choice's key; off for any other (Ollama, Gemini, a CLI, a server of its own),
//! as a decisions model is OpenAI's or OpenRouter's alone, and callers match by word overlap instead (which of a
//! session's facts are worth keeping is asked of the chosen chat model there: `crate::extract::worth`). A person's own
//! notes go only to the one on the route every other model call takes ([`Decider::on_extraction_route`]).
//!
//! An org whose `judge_model` is `langchain/raven-1` has its sessions judged by that model, LangChain's, made to read
//! an agent's whole run, at OpenRouter's `POST /api/v1/decisions` ([`Decider::of_runs`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::extract::llm::{self, Route, providers_own};
use crate::settings;

/// The two APIs: OpenAI's (`input`, a list of named questions, `predicate`) and OpenRouter's (`state`, questions
/// by name, `noul`).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Api {
    OpenAi,
    OpenRouter,
}

impl Api {
    /// What `AMPUP_MEMORY_DECIDE` says: nothing (None), `off` (`Some(None)`) or whose.
    fn named() -> Option<Option<Self>> {
        settings::DECIDE.given().map(|d| match d {
            "openai" => Some(Api::OpenAi),
            "openrouter" => Some(Api::OpenRouter),
            _ => None,
        })
    }

    fn vendor(self) -> &'static str {
        match self {
            Api::OpenAi => "openai",
            Api::OpenRouter => "openrouter",
        }
    }

    fn url(self) -> &'static str {
        match self {
            Api::OpenAi => "https://api.openai.com/v1/decisions",
            Api::OpenRouter => "https://openrouter.ai/api/alpha/decisions",
        }
    }

    fn model(self) -> &'static str {
        match self {
            Api::OpenAi => "gpt-6-luna",
            Api::OpenRouter => "typesafe/jev-1.13",
        }
    }

    /// The vendor's own variable.
    fn key(self) -> Option<String> {
        let name = match self {
            Api::OpenAi => "OPENAI_API_KEY",
            Api::OpenRouter => "OPENROUTER_API_KEY",
        };
        std::env::var(name).ok().filter(|v| !v.trim().is_empty())
    }
}

/// Refuses to start where a key would be sent to somebody else's address ([`Decider::configured`]).
pub(crate) fn check() -> Result<()> {
    Decider::from_env()?;
    Decider::on_extraction_route()?;
    Ok(())
}

/// Questions per request: a request's state is read once for all of them.
pub(crate) const QUESTIONS_PER_REQUEST: usize = 40;

/// The model that reads an agent's run ([`Decider::of_runs`]), as an org's `judge_model` names it, where it is asked,
/// and the most questions it takes in one request.
pub(crate) const RUNS_MODEL: &str = "langchain/raven-1";
const RUNS_URL: &str = "https://openrouter.ai/api/v1/decisions";
const RUNS_QUESTIONS: usize = 10;

/// One question about the state.
pub enum Question {
    /// How likely it is that the instruction holds, in [0, 1].
    Likely(String),
    /// Which of the options (name, when it applies) the instruction's answer is. Options made in code are given with
    /// [`options`]; ones read from data (an organization's kinds of task) are built as they are.
    Choice(String, Vec<(String, String)>),
}

/// Options for a [`Question::Choice`] written in code: each (name, when it applies).
pub fn options(o: &[(&str, &str)]) -> Vec<(String, String)> {
    o.iter()
        .map(|(n, w)| (n.to_string(), w.to_string()))
        .collect()
}

/// A model's answer to a [`Question`].
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Likely(f64),
    /// `confidence` is the API's (how far the choice stands above the next); `probability` the choice's own, where
    /// the API gives each option's (else the confidence).
    Choice {
        choice: String,
        confidence: f64,
        probability: f64,
    },
}

impl Answer {
    /// The likelihood a [`Question::Likely`] got; 0 for any other answer.
    pub fn likely(&self) -> f64 {
        match self {
            Answer::Likely(p) => *p,
            Answer::Choice { .. } => 0.0,
        }
    }

    /// Whether this is `option`, chosen with at least `min` confidence.
    pub fn chose(&self, option: &str, min: f64) -> bool {
        matches!(self, Answer::Choice { choice, confidence, .. } if choice == option && *confidence >= min)
    }
}

/// A decisions model to ask.
#[derive(Clone)]
pub struct Decider {
    api: Api,
    url: String,
    key: Option<String>,
    model: String,
    /// The most questions a request takes.
    per_request: usize,
    /// Requests made and what they cost (USD, as the API reports it).
    spent: Arc<Mutex<(usize, f64)>>,
}

/// What a caller makes of a request's answers, as attributes for its span ([`Decider::decide_noting`]).
pub type Noting<'a> = dyn Fn(&HashMap<String, Answer>) -> Vec<(&'static str, Value)> + Sync + 'a;

/// The caller owns this so a cancelled decision can still say what it was waiting for.
/// Keep only timing and transport metadata, never the request or response.
pub(crate) struct Progress {
    stage: &'static str,
    since: Instant,
    attempt: u8,
    last_status: Option<u16>,
}

impl Progress {
    pub(crate) fn new() -> Self {
        Self {
            stage: "prepare",
            since: Instant::now(),
            attempt: 0,
            last_status: None,
        }
    }

    fn enter(&mut self, stage: &'static str) {
        self.stage = stage;
        self.since = Instant::now();
    }
}

impl std::fmt::Display for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "stage={} stage_ms={} attempt={}",
            self.stage,
            self.since.elapsed().as_millis(),
            self.attempt
        )?;
        if let Some(status) = self.last_status {
            write!(f, " last_http_status={status}")?;
        }
        Ok(())
    }
}

impl Decider {
    /// The decisions model the environment configures, if any.
    pub fn from_env() -> Result<Option<Self>> {
        let api = match Api::named() {
            Some(Some(api)) => api,
            Some(None) => return Ok(None),
            // Every model on the one switch (`AMPUP_MEMORY_LLM`, or `llm.json`): its route or none, whatever keys
            // the environment holds, so nothing goes where the switch doesn't send it.
            None if llm::chosen() => {
                return llm::configured()
                    .map_or(Ok(None), |l| Self::on_route(&Route::of_switch(l)));
            }
            None if Api::OpenAi.key().is_some() => Api::OpenAi,
            None if Api::OpenRouter.key().is_some() => Api::OpenRouter,
            None if settings::DECIDE_KEY.given().is_some()
                || settings::DECIDE_URL.given().is_some() =>
            {
                Api::OpenAi
            }
            None => return Ok(None),
        };
        Self::configured(api, api.key()).map(Some)
    }

    /// `api`'s decisions model as `AMPUP_MEMORY_DECIDE_URL`, `_KEY` and `_MODEL` have it, else at the vendor's own
    /// address with `key`, which is the vendor's and goes nowhere else.
    fn configured(api: Api, key: Option<String>) -> Result<Self> {
        let url = settings::DECIDE_URL.given();
        let own = settings::DECIDE_KEY.given();
        if own.is_none()
            && key.is_some()
            && let Some(u) = &url
            && !providers_own(api.vendor(), u)
        {
            anyhow::bail!(
                "AMPUP_MEMORY_DECIDE_URL isn't {}'s own address, so {}'s key isn't sent to it: set the key it takes \
                 as AMPUP_MEMORY_DECIDE_KEY",
                api.vendor(),
                api.vendor()
            );
        }
        Ok(Self {
            url: url.unwrap_or_else(|| api.url().into()),
            key: own.or(key),
            ..Self::at_vendor(api, None)
        })
    }

    /// `api`'s decisions model at the vendor's own address.
    fn at_vendor(api: Api, key: Option<String>) -> Self {
        Self {
            api,
            url: api.url().into(),
            key,
            model: (settings::DECIDE_MODEL.given()).unwrap_or_else(|| api.model().into()),
            per_request: QUESTIONS_PER_REQUEST,
            spent: Arc::default(),
        }
    }

    /// The model that reads an agent's run, for how a session's advice worked out ([`crate::sessions::judge`]). It
    /// reads a person's transcript, so only where [`Decider::on_extraction_route`] has a decisions model at
    /// OpenRouter's own address, with that one's key: none on any other route, or with `AMPUP_MEMORY_DECIDE=off`.
    /// Its state is the run's messages, each `{role, content}`.
    pub fn of_runs() -> Result<Option<Self>> {
        Ok(Self::on_extraction_route()?
            .filter(|d| d.on_openrouter() && d.url == Api::OpenRouter.url())
            .map(|d| Self {
                url: RUNS_URL.into(),
                model: RUNS_MODEL.into(),
                per_request: RUNS_QUESTIONS,
                ..d
            }))
    }

    /// The decisions model on the route every role's model takes ([`Route::of_roles`]), for what only that route may
    /// read: a person's own notes, which they keep for themselves. OpenRouter's decisions model where the roles run on
    /// OpenRouter (with their key, so its account's data and provider settings apply), OpenAI's where they run on
    /// OpenAI's own API. None where they run elsewhere (Anthropic, Bedrock, Vertex, Cortex) or are off, and none where
    /// `AMPUP_MEMORY_DECIDE` is off or names another vendor. Where they run on a server of its own
    /// (`AMPUP_MEMORY_LLM_URL`), none but one that same server has: `AMPUP_MEMORY_DECIDE` names the vendor whose API it
    /// speaks, and `AMPUP_MEMORY_DECIDE_URL` an address on it. So an OpenAI key in the environment never takes notes to
    /// OpenAI when the rest goes through OpenRouter.
    pub fn on_extraction_route() -> Result<Option<Self>> {
        // `llm.json` says off and a key set since turned the roles on: `from_env` asks no decisions model there either.
        if settings::EXTRACT.given().is_none() && llm::chosen() && llm::configured().is_none() {
            return Ok(None);
        }
        let on = Route::of_roles().map_or(Ok(None), |r| Self::on_route(&r))?;
        // `AMPUP_MEMORY_DECIDE_MODEL` is `from_env`'s vendor's, which a key alone in the environment may have chosen.
        let default = Api::named().is_none() && !llm::chosen();
        Ok(on.map(|d| Self {
            model: if default {
                d.api.model().into()
            } else {
                d.model
            },
            ..d
        }))
    }

    fn on_route(route: &Route) -> Result<Option<Self>> {
        let api = match route.provider.as_str() {
            "openai" => Api::OpenAi,
            "openrouter" | "openrouter-batch" => Api::OpenRouter,
            _ => return Ok(None),
        };
        let named = match Api::named() {
            Some(named) if named != Some(api) => return Ok(None),
            named => named.is_some(),
        };
        if !route.own_address() {
            let there = |u: Option<&String>| Some(reqwest::Url::parse(u?).ok()?.origin());
            let decide = settings::DECIDE_URL.given();
            if !named || decide.is_none() || there(decide.as_ref()) != there(route.url.as_ref()) {
                return Ok(None);
            }
            return Self::configured(api, None).map(Some);
        }
        let Some(key) = route.key.clone().or_else(|| api.key()) else {
            return Ok(None);
        };
        match named {
            true => Self::configured(api, Some(key)).map(Some),
            false => Ok(Some(Self::at_vendor(api, Some(key)))),
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Whether this asks OpenRouter's decisions API (the route [`crate::advice_route::FIT_ORDERS`] was measured on).
    pub fn on_openrouter(&self) -> bool {
        self.api == Api::OpenRouter
    }

    /// Requests made so far, and what they cost.
    pub fn spent(&self) -> (usize, f64) {
        *self.spent.lock().unwrap()
    }

    /// Every question's answer, by its name, about `state`. A question the model didn't answer has none.
    pub async fn decide(
        &self,
        state: &Value,
        questions: Vec<(String, Question)>,
    ) -> Result<HashMap<String, Answer>> {
        self.decide_noting(state, questions, &|_| vec![]).await
    }

    /// [`Decider::decide`], each request's span ([`memstore_core::genai_trace`]) saying also what `note` makes of
    /// the answers so far: what the caller does with them (a judged item kept or dropped), as attributes.
    pub async fn decide_noting(
        &self,
        state: &Value,
        questions: Vec<(String, Question)>,
        note: &Noting<'_>,
    ) -> Result<HashMap<String, Answer>> {
        self.decide_tracking(state, questions, note, &mut Progress::new())
            .await
    }

    pub(crate) async fn decide_tracking(
        &self,
        state: &Value,
        questions: Vec<(String, Question)>,
        note: &Noting<'_>,
        progress: &mut Progress,
    ) -> Result<HashMap<String, Answer>> {
        let mut out = HashMap::new();
        let mut questions = questions.into_iter().peekable();
        while questions.peek().is_some() {
            let batch: Vec<(String, Question)> =
                questions.by_ref().take(self.per_request).collect();
            // What a span shows of it, read before the request takes the questions: what is asked, as a person reads it.
            let asked = memstore_core::genai_trace::enabled().then(|| asked(&batch));
            let prompt = memstore_core::genai_trace::enabled().then(|| template(&batch));
            let body = self.request(state, batch);
            // Not for an org past its model allowance or its expiry (`crate::limits`): the question waits.
            crate::extract::model_gate()?;
            let started = std::time::Instant::now();
            // Its span ([`memstore_core::genai_trace`]): the request as the user message, the answers as the reply.
            let provider = match self.api {
                Api::OpenRouter => "openrouter",
                Api::OpenAi => "openai",
            };
            let mut span =
                memstore_core::genai_trace::Call::start_as("decide", "chat", provider, &self.model);
            span.set("memstore.decisions", true);
            span.default_task("decide");
            if let Some(p) = &prompt {
                span.made_from(p);
            }
            if span.on() {
                // The questions as its instructions, the text they are asked about as what it was sent.
                span.system(asked.as_deref().unwrap_or_default());
                span.prompt(&readable(state));
            }
            let v = match self.send(&body, progress).await {
                Ok(v) => v,
                Err(e) => {
                    span.fail(&e);
                    return Err(e);
                }
            };
            // OpenRouter's v1 decisions say `input_tokens` and `output_tokens`, the others as a chat reply does.
            let count = |a: &str, b: &str| {
                let u = &v["usage"];
                u[a].as_u64().or_else(|| u[b].as_u64()).unwrap_or_default()
            };
            let read = count("prompt_tokens", "input_tokens");
            let wrote = count("completion_tokens", "output_tokens");
            if span.on() {
                span.usage(read, wrote);
                span.cost(v["usage"]["cost"].as_f64());
                span.response_model(v["model"].as_str());
                span.answer(&answered(&v["answers"]), Some("stop"));
                span.ok();
            }
            crate::limits::count(&self.model, read + wrote);
            crate::limits::spent(&self.model, &v["usage"]);
            let latency_ms = started.elapsed().as_millis() as u64;
            // Routing's waits on this model follow how long it takes.
            crate::advice_route::heard(&self.model, started.elapsed());
            // OpenRouter answers by name; OpenAI in a list, each naming its question.
            let answers: Vec<(String, &Value)> = match &v["answers"] {
                Value::Object(m) => m.iter().map(|(k, a)| (k.clone(), a)).collect(),
                Value::Array(l) => l
                    .iter()
                    .filter_map(|a| Some((a["name"].as_str()?.to_string(), a)))
                    .collect(),
                _ => vec![],
            };
            let answered = answers.len();
            // Kept whole when made for work that is logged (`crate::extract::train_log`): the request as sent
            // and the reply as it came, the way a chat call is.
            progress.enter("train_log");
            crate::extract::train_log::record(crate::extract::train_log::Call {
                backend: "decisions",
                model: &self.model,
                body: &body,
                prompt: &body.to_string(),
                max_tokens: 0,
                reply: &v.to_string(),
                finish: Some("stop"),
                usable: answered > 0,
                cached: false,
                batch: false,
                tokens: (read, wrote),
                latency_ms,
            })
            .await;
            for (name, a) in answers {
                // A refusal, or a type this doesn't know, is no answer.
                let answer = match a["type"].as_str() {
                    Some("noul") => a["noul"].as_f64().map(Answer::Likely),
                    Some("predicate") => a["probability"].as_f64().map(Answer::Likely),
                    Some("choice") => a["choice"].as_str().map(|c| {
                        let confidence = a["confidence"].as_f64().unwrap_or_default();
                        // OpenAI's a list of `{value, probability}`, OpenRouter's an object by option.
                        let probability = match &a["probabilities"] {
                            Value::Object(m) => m.get(c).and_then(Value::as_f64),
                            l => l
                                .as_array()
                                .into_iter()
                                .flatten()
                                .find(|p| p["value"] == c)
                                .and_then(|p| p["probability"].as_f64()),
                        }
                        .unwrap_or(confidence);
                        Answer::Choice {
                            choice: c.to_string(),
                            confidence,
                            probability,
                        }
                    }),
                    _ => None,
                };
                if let Some(answer) = answer {
                    out.insert(name, answer);
                }
            }
            if span.on() {
                for (k, v) in note(&out) {
                    span.set(k, v);
                }
            }
            drop(span);
            let mut spent = self.spent.lock().unwrap();
            spent.0 += 1;
            spent.1 += v["usage"]["cost"].as_f64().unwrap_or_default();
        }
        Ok(out)
    }

    /// The request body for `questions` about `state`, as the API takes it.
    fn request(&self, state: &Value, questions: Vec<(String, Question)>) -> Value {
        match self.api {
            Api::OpenRouter => {
                let qs: serde_json::Map<String, Value> = questions
                    .into_iter()
                    .map(|(name, q)| {
                        let q = match q {
                            Question::Likely(i) => json!({"type": "noul", "instructions": i}),
                            Question::Choice(i, options) => {
                                let criteria: serde_json::Map<String, Value> = options
                                    .into_iter()
                                    .map(|(o, when)| (o, json!(when)))
                                    .collect();
                                json!({"type": "choice", "instructions": i, "criteria": criteria})
                            }
                        };
                        (name, q)
                    })
                    .collect();
                json!({"model": self.model, "state": state, "questions": qs})
            }
            Api::OpenAi => {
                let qs: Vec<Value> = questions
                    .into_iter()
                    .map(|(name, q)| match q {
                        Question::Likely(i) => {
                            json!({"type": "predicate", "name": name, "instructions": i})
                        }
                        Question::Choice(i, options) => json!({"type": "choice", "name": name,
                            "instructions": i,
                            "choices": options.into_iter()
                                .map(|(o, when)| json!({"value": o, "description": when}))
                                .collect::<Vec<_>>()}),
                    })
                    .collect();
                let input = match state {
                    Value::String(s) => s.clone(),
                    v => serde_json::to_string_pretty(v).unwrap_or_default(),
                };
                json!({"model": self.model, "input": input, "questions": qs})
            }
        }
    }

    /// One request, tried again once on a rate limit or a server error.
    async fn send(&self, body: &Value, progress: &mut Progress) -> Result<Value> {
        static HTTP: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .expect("an HTTP client")
        });
        progress.attempt = 0;
        progress.last_status = None;
        loop {
            progress.attempt += 1;
            let mut req = HTTP.post(&self.url).json(body);
            if self.url.starts_with("https://openrouter.ai/") {
                req = memstore_core::genai_trace::to_openrouter(req);
            }
            if let Some(k) = &self.key {
                req = req.bearer_auth(k);
            }
            progress.enter("response_headers");
            let res = req.send().await.context("decisions request")?;
            crate::loops::moved();
            let status = res.status();
            progress.last_status = Some(status.as_u16());
            progress.enter("response_body");
            let text = res.text().await.unwrap_or_default();
            if status.is_success() {
                return serde_json::from_str(&text).context("decisions reply is not JSON");
            }
            if progress.attempt < 2 && (status.as_u16() == 429 || status.is_server_error()) {
                progress.enter("retry_backoff");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            anyhow::bail!(
                "decisions model answered {status}: {}",
                text.chars().take(300).collect::<String>()
            );
        }
    }
}

/// The text a decision is asked about, as a person reads it: a string as it is (unless it is an object's JSON), an
/// object as one `key: value` line per field it fills (a list one item a line), so a trace's title is the first thing said, never a JSON brace.
fn readable(state: &Value) -> String {
    fn put(out: &mut String, key: Option<&str>, v: &Value, depth: usize) {
        let pad = "  ".repeat(depth);
        let empty = match v {
            Value::Null => true,
            Value::String(t) => t.trim().is_empty(),
            Value::Array(a) => a.is_empty(),
            Value::Object(o) => o.is_empty(),
            _ => false,
        };
        if empty {
            return;
        }
        let label = key
            .map(|k| format!("{}: ", k.replace('_', " ")))
            .unwrap_or_default();
        match v {
            Value::String(t) => out.push_str(&format!("{pad}{label}{t}\n")),
            Value::Array(a) => {
                if key.is_some() {
                    out.push_str(&format!("{pad}{}\n", label.trim_end()));
                }
                for x in a {
                    match x {
                        Value::String(t) => out.push_str(&format!("{pad}- {t}\n")),
                        x => put(out, None, x, depth + 1),
                    }
                }
            }
            Value::Object(o) => {
                if key.is_some() {
                    out.push_str(&format!("{pad}{}\n", label.trim_end()));
                }
                for (k, x) in o {
                    put(out, Some(k), x, depth + usize::from(key.is_some()));
                }
            }
            v => out.push_str(&format!("{pad}{label}{v}\n")),
        }
    }
    match state {
        // A state sent as JSON text (the fit check's, its fields in an order of its own) reads as the object it is.
        Value::String(t) => match serde_json::from_str::<Value>(t) {
            Ok(v @ Value::Object(_)) => {
                let mut out = String::new();
                put(&mut out, None, &v, 0);
                out.trim_end().to_string()
            }
            _ => t.clone(),
        },
        v => {
            let mut out = String::new();
            put(&mut out, None, v, 0);
            out.trim_end().to_string()
        }
    }
}

/// The prompt a request of `questions` is made from: the decision named where it is asked
/// ([`memstore_core::genai_trace::with_prompt`]; `decide` where none is). Its version is the one the caller gave,
/// from the fixed text its questions are made from, where its questions carry data (a statement, a situation);
/// else, where the caller named only the decision, the hash of its questions (what each asks and its options, once
/// each, in order; never their names, which may name the items asked about, nor the text asked about).
fn template(questions: &[(String, Question)]) -> memstore_core::genai_trace::Prompt {
    use memstore_core::genai_trace::{Prompt, current_prompt, version};
    let named = current_prompt();
    if let Some(p) = &named
        && p.version != version(&[])
    {
        return p.clone();
    }
    let mut parts: Vec<&str> = vec![];
    for (_, q) in questions {
        let (i, options) = match q {
            Question::Likely(i) => (i, &[][..]),
            Question::Choice(i, o) => (i, &o[..]),
        };
        parts.push(i);
        for (o, when) in options {
            parts.extend([o.as_str(), when.as_str()]);
        }
    }
    let mut seen = std::collections::HashSet::new();
    parts.retain(|p| seen.insert(*p));
    Prompt {
        name: named.as_ref().map_or("decide", |p| p.name),
        version: version(&parts),
    }
}

/// The questions of one request as a person reads them, for its span: each by its name, what it asks and, for a
/// choice, its options and when each applies.
fn asked(questions: &[(String, Question)]) -> String {
    let mut out = String::from("Answer each question about the text.\n");
    for (name, q) in questions {
        match q {
            Question::Likely(i) => out.push_str(&format!("\n{name} (how likely, 0 to 1): {i}\n")),
            Question::Choice(i, options) => {
                out.push_str(&format!("\n{name} (one of {}): {i}\n", options.len()));
                for (o, when) in options {
                    out.push_str(&format!("  - {o}: {when}\n"));
                }
            }
        }
    }
    out
}

/// A request's answers as a person reads them, for its span: each question's name and its answer (a choice with
/// its confidence, or a likelihood), in either API's shape.
fn answered(answers: &Value) -> String {
    let line = |name: &str, a: &Value| -> String {
        let num = |k: &str| a[k].as_f64().map(|x| format!("{x:.2}"));
        if let Some(c) = a["choice"].as_str() {
            match num("confidence") {
                Some(conf) => format!("{name}: {c} (confidence {conf})"),
                None => format!("{name}: {c}"),
            }
        } else if let Some(p) = num("noul").or_else(|| num("probability")) {
            format!("{name}: {p} likely")
        } else {
            format!("{name}: {a}")
        }
    };
    match answers {
        Value::Object(m) => m
            .iter()
            .map(|(n, a)| line(n, a))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Array(l) => l
            .iter()
            .map(|a| line(a["name"].as_str().unwrap_or("?"), a))
            .collect::<Vec<_>>()
            .join("\n"),
        v => v.to_string(),
    }
}
