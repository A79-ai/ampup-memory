//! Mask email addresses in server logs with a keyed, stable label so lines about the same
//! person still correlate without exposing addresses in plain text.
//!
//! Controlled by `AMPUP_MEMORY_LOG_USER_IDS` (off by default). When `AMPUP_MEMORY_SECRET_KEY` is
//! set, its bytes key the HMAC-SHA256 label so labels stay stable across restarts and replicas;
//! when unset, a random per-process key is generated once so labels still correlate within one run
//! without allowing dictionary hashing.

use std::borrow::Cow;
use std::sync::OnceLock;

use hmac::{Hmac, KeyInit, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};

const PREFIX: &str = "u:";

type HmacSha256 = Hmac<Sha256>;

fn log_key() -> &'static [u8; 32] {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    KEY.get_or_init(|| {
        if let Ok(Some(secret)) = crate::auth::secret::SecretKey::from_env() {
            let mut h = Sha256::new();
            h.update(b"ampup-memory-log-user:");
            h.update(secret.raw_bytes());
            return h.finalize().into();
        }
        let mut buf = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut buf);
        buf
    })
}

/// Whether full user and admin IDs should be logged unmasked (`AMPUP_MEMORY_LOG_USER_IDS`).
pub fn full_ids() -> bool {
    crate::settings::LOG_USER_IDS.get()
}

/// A user or admin ID as a server log line should write it: raw when `AMPUP_MEMORY_LOG_USER_IDS`
/// is on, otherwise a short keyed label `u:<12 hex chars>`.
pub fn id(user: &str) -> Cow<'_, str> {
    if user.is_empty() || user == "-" || full_ids() {
        return Cow::Borrowed(user);
    }
    let norm = user.trim().to_lowercase();
    let mut mac = HmacSha256::new_from_slice(log_key()).expect("HMAC accepts any 32-byte key");
    mac.update(norm.as_bytes());
    let tag = mac.finalize().into_bytes();
    Cow::Owned(format!(
        "{PREFIX}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        tag[0], tag[1], tag[2], tag[3], tag[4], tag[5]
    ))
}

/// Scrubs email-like tokens (`local@domain`) from log text using [`id`], leaving non-email
/// `@` tokens such as `image@sha256:…` untouched.
pub fn scrub(text: &str) -> Cow<'_, str> {
    if full_ids() || !text.contains('@') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut search = 0usize;

    while let Some(rel_at) = text[search..].find('@') {
        let at = search + rel_at;
        let mut start = at;
        for (idx, ch) in text[copied..at].char_indices().rev() {
            if is_local_char(ch) {
                start = copied + idx;
            } else {
                break;
            }
        }
        while start < at && matches!(text[start..at].chars().next(), Some('\'' | '.')) {
            start += 1;
        }

        let after_at = at + 1;
        let mut end = after_at;
        for (idx, ch) in text[after_at..].char_indices() {
            if is_domain_char(ch) {
                end = after_at + idx + ch.len_utf8();
            } else {
                break;
            }
        }
        while end > after_at && matches!(text[after_at..end].chars().next_back(), Some('.' | '-')) {
            end -= 1;
        }

        let local = &text[start..at];
        let domain = &text[after_at..end];
        if !local.is_empty()
            && !domain.is_empty()
            && domain.contains('.')
            && !domain.starts_with('.')
            && domain.chars().any(char::is_alphabetic)
        {
            out.push_str(&text[copied..start]);
            out.push_str(&id(&text[start..end]));
            copied = end;
            search = end;
        } else {
            search = after_at;
        }
    }

    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

fn is_local_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-' | '\'')
}

fn is_domain_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '-')
}
