//! Engine keys, minted and revoked through the engine's `/admin` on its local port (127.0.0.1, where its one
//! caller is its admin). The keys work only on its keyed port, which the front forwards to.
//!
//! `{"op":"create_key","name","role":"reader"|"writer","key":"msk_<64 hex>","expires_at":<epoch seconds>}`,
//! `{"op":"revoke_key","name"}`. Key names are lower-case letters, digits and single underscores.
//!
//! A cloud app's key is a **held** reader key where the engine has them (`"held": true`): it reads as a reader, and
//! what it writes waits in the engine's held queue for the person's approval ([`create_app`]).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use super::store::random_hex;
use crate::engine;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Reader,
    Writer,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Reader => "reader",
            Role::Writer => "writer",
        }
    }
}

/// A new engine key, `msk_` and 64 hex digits, made here and sent to the engine once (it keeps only its hash).
pub fn new_secret() -> String {
    format!("msk_{}", random_hex(32))
}

/// Creates the engine key `name` with `secret`, expiring at `expires_at` (epoch seconds).
pub fn create(port: u16, name: &str, role: Role, secret: &str, expires_at: u64) -> Result<()> {
    admin(
        port,
        &json!({"op": "create_key", "name": name, "role": role.name(), "key": secret, "expires_at": expires_at}),
    )
    .with_context(|| format!("create the engine key {name}"))?;
    Ok(())
}

/// Creates a cloud app's engine key `name`: a held reader key (its writes wait for the person's approval) where the
/// engine has them, else a plain reader key (its writes refused). Answers whether it is held, as the engine's own
/// list of keys says: an engine that doesn't know `held` makes the plain reader it also is, and says nothing of it.
pub fn create_app(port: u16, name: &str, secret: &str, expires_at: u64) -> Result<bool> {
    let held = json!({"op": "create_key", "name": name, "role": "reader", "held": true, "key": secret,
                      "expires_at": expires_at});
    match admin(port, &held) {
        Ok(_) => Ok(held_names(port).is_ok_and(|n| n.iter().any(|k| k == name))),
        // Refused (an engine that holds no writes here): a plain reader key.
        Err(e) if refused(&e) => {
            create(port, name, Role::Reader, secret, expires_at)?;
            Ok(false)
        }
        Err(e) => Err(e).with_context(|| format!("create the engine key {name}")),
    }
}

/// Whether the engine refused a request (400 or 403), rather than failing to answer it.
fn refused(e: &anyhow::Error) -> bool {
    let m = format!("{e:#}");
    m.contains("answered 400") || m.contains("answered 403")
}

/// The names of the engine's held keys: those whose writes wait for the person's approval.
pub fn held_names(port: u16) -> Result<Vec<String>> {
    let v = admin(port, &json!({"op": "show"}))?;
    Ok(v.pointer("/view/keys")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(_, k)| k["held"] == true)
                .map(|(n, _)| n.clone())
                .collect()
        })
        .unwrap_or_default())
}

/// Revokes the engine key `name`. One the engine doesn't have is already gone: Ok.
pub fn revoke(port: u16, name: &str) -> Result<()> {
    match admin(port, &json!({"op": "revoke_key", "name": name})) {
        Ok(_) => Ok(()),
        Err(e) if format!("{e:#}").contains("has no key") => Ok(()),
        Err(e) => Err(e).with_context(|| format!("revoke the engine key {name}")),
    }
}

/// The names of the engine's keys (`show`).
pub fn names(port: u16) -> Result<Vec<String>> {
    let v = admin(port, &json!({"op": "show"}))?;
    Ok(v.pointer("/view/keys")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default())
}

/// `name` as an engine key name: lower-case letters and digits, single underscores, at most `max` characters.
pub fn key_name(name: &str, max: usize) -> String {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
        if out.len() >= max {
            break;
        }
    }
    out.trim_end_matches('_').to_string()
}

/// `POST /admin` on the engine's local port, its JSON answer (an error for any status but 200).
pub fn admin(port: u16, body: &Value) -> Result<Value> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .with_context(|| format!("the engine on 127.0.0.1:{port} doesn't answer"))?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    let text = body.to_string();
    let req = format!(
        "POST /admin HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nAccept: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    s.write_all(req.as_bytes())?;
    let mut buf = Vec::new();
    s.take(8 << 20).read_to_end(&mut buf)?;
    let all = String::from_utf8_lossy(&buf);
    let (head, rest) = all
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("the engine's answer had no body"))?;
    let status = head.split_whitespace().nth(1).unwrap_or("");
    let rest = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        engine::dechunk(rest)
    } else {
        rest.to_string()
    };
    let v: Value = serde_json::from_str(rest.trim()).unwrap_or(Value::String(rest.trim().into()));
    if status != "200" {
        let why = v["error"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| v.to_string());
        bail!("the engine answered {status}: {why}");
    }
    Ok(v)
}
