//! The email Claude Code Wrapped asks for (`ampup-memory-client wrapped`), checked with a code: no account is made and
//! no one signs in.
//!
//! - `POST /wrapped/email` `{"email": …}` mails a six-digit code to the address and answers `{"token": …}`: the
//!   address, the code and when it lapses (ten minutes), sealed under this server's `AMPUP_MEMORY_SECRET_KEY`. Nothing
//!   is kept here, so any replica can check it.
//! - `POST /wrapped/verify` `{"token": …, "code": …}` answers `{"email": …}` once the code matches, and passes the
//!   address on: to a HubSpot form where `AMPUP_MEMORY_WRAPPED_HUBSPOT` names one (`<portal id>/<form id>`), else to
//!   the log.
//!
//! An address gets at most five codes an hour, a token five tries, and the server sixty codes a minute: in this
//! replica's memory, as the rate limits are (`ratelimit`). Without mail configured (`mail`), the code is logged
//! instead of mailed, for checking locally; without a secret key, both routes answer 503.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use serde_json::{Value, json};

use super::State;
use crate::mail;

pub const EMAIL_PATH: &str = "/wrapped/email";
pub const VERIFY_PATH: &str = "/wrapped/verify";

/// What the sealed token is bound to, so no other sealed token opens here.
const CONTEXT: &str = "wrapped-email";
const LIFETIME: u64 = 600;
const CODES_PER_EMAIL: usize = 5;
const CODES_PER_MINUTE: usize = 60;
const TRIES_PER_TOKEN: usize = 5;

pub(super) fn is_path(path: &str) -> bool {
    path == EMAIL_PATH || path == VERIFY_PATH
}

/// `POST /wrapped/email` or `/wrapped/verify`. Boxed, as `join::route` is, to keep the caller's frame small.
pub(super) fn route(
    state: Arc<State>,
    req: hyper::Request<hyper::body::Incoming>,
) -> Pin<Box<dyn Future<Output = hyper::Response<Full<Bytes>>> + Send>> {
    Box::pin(serve(state, req))
}

fn reply(status: u16, body: Value) -> hyper::Response<Full<Bytes>> {
    hyper::Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

async fn serve(
    state: Arc<State>,
    req: hyper::Request<hyper::body::Incoming>,
) -> hyper::Response<Full<Bytes>> {
    if req.method() != hyper::Method::POST {
        return reply(405, json!({"error": "POST"}));
    }
    let Some(key) = state.secret_key.clone() else {
        return reply(
            503,
            json!({"error": "this server can't check emails: it has no AMPUP_MEMORY_SECRET_KEY"}),
        );
    };
    let verify = req.uri().path() == VERIFY_PATH;
    let body: Value = match http_body_util::Limited::new(req.into_body(), 4 << 10)
        .collect()
        .await
    {
        Ok(b) => serde_json::from_slice(&b.to_bytes()).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    if verify {
        check(&key, &body).await
    } else {
        send(&key, &body).await
    }
}

/// The address, lower-cased, if it looks like one: something@domain.tld, no spaces, at most 254 characters.
fn address(s: &str) -> Option<String> {
    let s = s.trim().to_lowercase();
    let (local, domain) = s.split_once('@')?;
    let ok = s.len() <= 254
        && !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('@')
        && !s
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "<>\"(),;:\\[]".contains(c));
    ok.then_some(s)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Counts in a sliding window, per key, in this replica's memory.
struct Window {
    hits: HashMap<String, Vec<Instant>>,
}

static LIMITS: Mutex<Option<Window>> = Mutex::new(None);

/// Records a hit on `key` unless it already has `max` within `span`: false when it has.
fn allow(key: &str, max: usize, span: Duration) -> bool {
    let mut g = LIMITS.lock().unwrap_or_else(|e| e.into_inner());
    let w = g.get_or_insert_with(|| Window {
        hits: HashMap::new(),
    });
    let now = Instant::now();
    if w.hits.len() > 50_000 {
        w.hits.retain(|_, v| {
            v.last()
                .is_some_and(|t| now.duration_since(*t) < Duration::from_secs(3600))
        });
    }
    let v = w.hits.entry(key.to_string()).or_default();
    v.retain(|t| now.duration_since(*t) < span);
    if v.len() >= max {
        return false;
    }
    v.push(now);
    true
}

async fn send(key: &crate::auth::secret::SecretKey, body: &Value) -> hyper::Response<Full<Bytes>> {
    let Some(email) = body["email"].as_str().and_then(address) else {
        return reply(
            400,
            json!({"error": "that doesn't look like an email address"}),
        );
    };
    if !allow("codes", CODES_PER_MINUTE, Duration::from_secs(60))
        || !allow(
            &format!("email:{email}"),
            CODES_PER_EMAIL,
            Duration::from_secs(3600),
        )
    {
        return reply(
            429,
            json!({"error": "too many codes asked for: try again in a while"}),
        );
    }
    let code = {
        use rand::Rng;
        format!("{:06}", rand::rngs::OsRng.gen_range(0..1_000_000u32))
    };
    let token = key.seal(
        CONTEXT,
        &json!({"e": email, "c": code, "x": unix_now() + LIFETIME}).to_string(),
    );
    let subject = format!("{code} is your AmpUp Memory Wrapped code");
    let text = format!(
        "Your code for Claude Code Wrapped is {code}.\n\nIt works for ten minutes. If you didn't ask for it, ignore this email.\n\nAmpUp Memory"
    );
    let html = format!(
        "<!doctype html><html><body style=\"margin:0;padding:24px;background:#ffffff\"><div style=\"max-width:520px;font:15px/1.5 -apple-system,Segoe UI,Helvetica,Arial,sans-serif;color:#18181b\"><p style=\"margin:0 0 14px\">Your code for Claude Code Wrapped:</p><p style=\"margin:0 0 18px;font:600 32px/1 ui-monospace,Menlo,monospace;letter-spacing:6px\">{code}</p><p style=\"margin:0 0 14px;color:#52525b\">It works for ten minutes. If you didn't ask for it, ignore this email.</p><p style=\"margin:0;color:#52525b\">AmpUp Memory</p></div></body></html>"
    );
    match mail::from_env() {
        Some(m) => {
            if let Err(e) = m.send(&email, &subject, &text, &html).await {
                eprintln!(
                    "wrapped email: the code didn't send by {}: {e:#}",
                    m.provider()
                );
                return reply(
                    502,
                    json!({"error": "the code couldn't be emailed: try again"}),
                );
            }
        }
        None => eprintln!("wrapped email: no mail is configured: the code for {email} is {code}"),
    }
    reply(200, json!({"token": token, "expires_in": LIFETIME}))
}

async fn check(key: &crate::auth::secret::SecretKey, body: &Value) -> hyper::Response<Full<Bytes>> {
    let (Some(token), Some(code)) = (body["token"].as_str(), body["code"].as_str()) else {
        return reply(400, json!({"error": "send the token and the code"}));
    };
    let Some(sealed) = key
        .unseal(CONTEXT, token)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    else {
        return reply(
            400,
            json!({"error": "that token isn't one this server made"}),
        );
    };
    let (Some(email), Some(want), Some(until)) = (
        sealed["e"].as_str(),
        sealed["c"].as_str(),
        sealed["x"].as_u64(),
    ) else {
        return reply(
            400,
            json!({"error": "that token isn't one this server made"}),
        );
    };
    if unix_now() > until {
        return reply(
            410,
            json!({"error": "the code has expired: ask for a new one"}),
        );
    }
    // Tries count per token, held for as long as the token works.
    let tries_key = format!("tries:{}", &token[token.len().saturating_sub(24)..]);
    if !allow(&tries_key, TRIES_PER_TOKEN, Duration::from_secs(LIFETIME)) {
        return reply(
            429,
            json!({"error": "too many wrong codes: ask for a new one"}),
        );
    }
    let given: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    if !constant_eq(given.as_bytes(), want.as_bytes()) {
        return reply(401, json!({"error": "that code isn't right"}));
    }
    keep(email).await;
    reply(200, json!({"email": email}))
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// Passes a checked address on: to the HubSpot form `AMPUP_MEMORY_WRAPPED_HUBSPOT` names, else to the log.
async fn keep(email: &str) {
    let form = std::env::var("AMPUP_MEMORY_WRAPPED_HUBSPOT")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let Some((portal, form)) = form.as_deref().and_then(|v| v.split_once('/')) else {
        eprintln!(
            "wrapped email: verified {email} (no AMPUP_MEMORY_WRAPPED_HUBSPOT: kept in the log only)"
        );
        return;
    };
    let url = format!("https://api.hsforms.com/submissions/v3/integration/submit/{portal}/{form}");
    let body = json!({"fields": [{"name": "email", "value": email}],
                      "context": {"pageName": "Claude Code Wrapped"}});
    match crate::deployment::client()
        .post(&url)
        .json(&body)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => {
            eprintln!("wrapped email: verified an address; passed to HubSpot")
        }
        Ok(r) => eprintln!(
            "wrapped email: verified {email}; HubSpot answered {}",
            r.status()
        ),
        Err(e) => eprintln!("wrapped email: verified {email}; HubSpot didn't answer: {e:#}"),
    }
}
