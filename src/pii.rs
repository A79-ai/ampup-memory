//! Personal identifiers in text an org's people and sources write, replaced before it is stored (`Settings::pii`).
//!
//! What it finds is what can be told from other digits by a check, so it rarely hits a number that is only a number:
//!
//! - payment card numbers: 13 to 19 digits, in groups split by spaces or dashes, that pass the Luhn check → `[card]`;
//! - US social security numbers: `123-45-6789`, with the ranges the SSA never issues left alone → `[ssn]`;
//! - IBANs: a country code, two check digits and up to 30 letters or digits, grouped by fours or not, that pass the
//!   mod-97 check → `[iban]`;
//! - international phone numbers: `+` and 8 to 15 digits, with spaces, dashes, dots and brackets → `[phone]`.
//!
//! Email addresses and names are not touched: a memory is mostly about who owns what, and an org's people are its
//! users' ids. The episode is stored redacted, so what is extracted from it, searched in it and exported from it is
//! too, and an id made from the redacted text is the same whenever the same text is sent again.
//!
//! Credentials are redacted in everything written as an episode, whatever the org's setting ([`ingested`]): the
//! hooks mask a session's before it leaves the machine, and connectors' records (pull requests, issues, Slack,
//! email) are masked here, with the same rules ([`memstore_client::hook::redact`]).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use prometheus::IntCounterVec;

/// Identifiers and credentials redacted, by kind. Served as `memstore_pii_redactions_total`.
pub static REDACTIONS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        prometheus::Opts::new(
            "memstore_pii_redactions_total",
            "Personal identifiers and credentials replaced in text before it was stored, by kind",
        ),
        &["kind"],
    )
    .unwrap()
});

/// What a pass redacted, by kind.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Found(pub BTreeMap<&'static str, usize>);

impl Found {
    /// Count these in `memstore_pii_redactions_total`.
    pub fn count(&self) {
        for (k, n) in &self.0 {
            REDACTIONS.with_label_values(&[k]).inc_by(*n as u64);
        }
    }

    pub fn total(&self) -> usize {
        self.0.values().sum()
    }

    pub fn add(&mut self, other: &Found) {
        for (k, n) in &other.0 {
            *self.0.entry(k).or_default() += n;
        }
    }

    fn one(&mut self, kind: &'static str) {
        *self.0.entry(kind).or_default() += 1;
    }
}

/// An episode's text as it is stored: credentials masked always, personal identifiers where `pii`. A body that is
/// JSON (Slack threads, email, calls, CRM updates) has its strings masked and stays JSON. Counted as kind
/// `credential` with the identifiers.
pub fn ingested(text: &str, pii: bool) -> (String, Found) {
    let mut found = Found::default();
    let masked = match serde_json::from_str::<serde_json::Value>(text) {
        Ok(mut v @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
            let n = mask_strings(&mut v);
            match n {
                0 => None,
                n => Some((v.to_string(), n)),
            }
        }
        _ => {
            let (t, n) = credentials(text);
            (n > 0).then_some((t, n))
        }
    };
    let text = match masked {
        Some((t, n)) => {
            *found.0.entry("credential").or_default() += n;
            std::borrow::Cow::Owned(t)
        }
        None => std::borrow::Cow::Borrowed(text),
    };
    if !pii {
        return (text.into_owned(), found);
    }
    let (t, more) = redact(&text);
    found.add(&more);
    (t, found)
}

/// A span's text as `otel_spans` keeps it, masked as tracing platforms mask a trace's values (LangSmith's secret
/// preset): credentials known by their form or by what names them, the value of a credential header or of an
/// attribute named for a secret (`api_key`, `db.password`), and personal identifiers where `pii`. Nothing is masked
/// for looking random, so ids (`gen_ai.response.id`, a user's id) stay as sent. The episode a conversation's spans
/// make for memory is masked in full on its own way in ([`ingested`]).
pub fn span_text(key: Option<&str>, text: &str, pii: bool) -> String {
    let mut found = Found::default();
    let out = if key.is_some_and(credential_header)
        || key.is_some_and(secret_attribute) && !never_secret(text)
    {
        *found.0.entry("credential").or_default() += 1;
        "[redacted]".to_string()
    } else {
        let masked = match serde_json::from_str::<serde_json::Value>(text) {
            Ok(mut v @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
                let n = mask_strings_with(&mut v, false);
                (n > 0).then(|| (v.to_string(), n))
            }
            _ => {
                let (t, n) = credentials_with(text, false);
                (n > 0).then_some((t, n))
            }
        };
        let t = match masked {
            Some((t, n)) => {
                *found.0.entry("credential").or_default() += n;
                t
            }
            None => text.to_string(),
        };
        if pii {
            let (t, more) = redact(&t);
            found.add(&more);
            t
        } else {
            t
        }
    };
    found.count();
    out
}

/// A request's or response's credential header, as OpenTelemetry names it (`http.request.header.authorization`).
fn credential_header(key: &str) -> bool {
    let header = key
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .replace('_', "-");
    key.contains(".header.")
        && matches!(
            header.as_str(),
            "authorization"
                | "proxy-authorization"
                | "cookie"
                | "set-cookie"
                | "x-api-key"
                | "api-key"
        )
}

/// An attribute or JSON key named for a secret. Each dotted part is read by its words (`snake_case`, `kebab-case`,
/// `camelCase`): a part names one where a word is a secret's name (`password`, `token`, `secret`, `cookie`, ...) or
/// two are (`api_key`, `privateKey`, `secretAccessKey`), and its own last word doesn't name something about a secret
/// instead (`api_key_name`, `api_key_id`, `token_count`). The key's last word must not either: `secret.value` and
/// `usage.api_key` and `openai.api.key` name a secret, `api_key.id` and `llm.token_count.prompt` don't. `max_tokens` names none.
fn secret_attribute(key: &str) -> bool {
    const ABOUT: [&str; 16] = [
        "name", "id", "ids", "count", "counts", "usage", "type", "length", "len", "ttl", "expiry",
        "expires", "at", "url", "uri", "details",
    ];
    let parts: Vec<Vec<String>> = key.split('.').map(words_of).collect();
    if parts
        .iter()
        .flatten()
        .last()
        .is_none_or(|w| ABOUT.contains(&w.as_str()))
    {
        return false;
    }
    // A pair may straddle a dot (`openai.api.key`, `private.key.value`): the key's last word already isn't an ABOUT one.
    let all: Vec<String> = parts.iter().flatten().cloned().collect();
    parts
        .iter()
        .any(|p| names_secret(p) && p.last().is_some_and(|w| !ABOUT.contains(&w.as_str())))
        || all.windows(2).any(|w| names_secret(w) && w[1] == "key")
}

/// The lower-cased words of one part of a key: split at `_`, `-` and a `camelCase` capital.
fn words_of(part: &str) -> Vec<String> {
    let mut words: Vec<String> = vec![];
    let mut word = String::new();
    let mut prev_lower = false;
    for c in part.chars() {
        if (!c.is_ascii_alphanumeric() || (c.is_ascii_uppercase() && prev_lower))
            && !word.is_empty()
        {
            words.push(std::mem::take(&mut word));
        }
        if c.is_ascii_alphanumeric() {
            word.push(c.to_ascii_lowercase());
        }
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Whether these words name a secret: one is a secret's name, or two together are (`api key`).
fn names_secret(words: &[String]) -> bool {
    const ONE: [&str; 13] = [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "apikey",
        "authorization",
        "credential",
        "credentials",
        "cookie",
        "privatekey",
        "accesskey",
        "secretkey",
    ];
    const BEFORE_KEY: [&str; 7] = [
        "api",
        "private",
        "access",
        "secret",
        "signing",
        "encryption",
        "master",
    ];
    words.iter().any(|w| ONE.contains(&w.as_str()))
        || words
            .windows(2)
            .any(|p| p[1] == "key" && BEFORE_KEY.contains(&p[0].as_str()))
}

/// `text` with each PEM private key's body masked (`-----BEGIN ... PRIVATE KEY-----` to its `END` line), and how
/// many: a key's base64 lines are known by the lines around them, not by their look.
fn private_keys(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut n = 0;
    while let Some(b) = rest.find("-----BEGIN ") {
        let Some(i) = rest[b + 11..].find("-----") else {
            break;
        };
        let body = b + 11 + i + 5;
        out.push_str(&rest[..body]);
        if !rest[b..body].contains("PRIVATE KEY") {
            rest = &rest[body..];
            continue;
        }
        out.push_str("[redacted]");
        n += 1;
        rest = rest[body..]
            .find("-----END ")
            .map_or("", |e| &rest[body + e..]);
    }
    out.push_str(rest);
    (out, n)
}

/// The credentials masked in each string of `v`, by key (`"password": "…"`) as well as by what the string holds.
fn mask_strings(v: &mut serde_json::Value) -> usize {
    mask_strings_with(v, true)
}

/// [`mask_strings`], guessing at random-looking words where `shapes`; where not, a key names a secret only as
/// [`secret_attribute`] says.
fn mask_strings_with(v: &mut serde_json::Value, shapes: bool) -> usize {
    use serde_json::Value;
    match v {
        Value::String(s) => {
            let (t, n) = credentials_with(s, shapes);
            if n > 0 {
                *s = t;
            }
            n
        }
        Value::Array(a) => a.iter_mut().map(|v| mask_strings_with(v, shapes)).sum(),
        Value::Object(o) => o
            .iter_mut()
            .map(|(k, v)| match v {
                // One word named for a secret is one, as `password: …` in text is (a message's text is not).
                Value::String(s)
                    if s.len() >= 4
                        && !s.contains(char::is_whitespace)
                        && !never_secret(s)
                        && if shapes {
                            credentials(&format!("{k}: Zq8xVb3kLm9P")).1 > 0
                        } else {
                            secret_attribute(k)
                        } =>
                {
                    *s = "[redacted]".into();
                    1
                }
                _ => mask_strings_with(v, shapes),
            })
            .sum(),
        _ => 0,
    }
}

/// `text` with its credentials masked ([`memstore_client::hook::redact`]), and how many words were. A word the hook
/// rules mask that can't be a credential is kept: a number (`max_tokens: 4096`), `true`, `false` or `null`, a short
/// lower-case route (`token: /mcp`), and one masked already (`[redacted]`, which a second pass would wrap again).
fn credentials(text: &str) -> (String, usize) {
    credentials_with(text, true)
}

/// [`credentials`], with [`crate::hook::redact_known`] where not `shapes`.
fn credentials_with(text: &str, shapes: bool) -> (String, usize) {
    let (keyless, keys) = private_keys(text);
    let (t, n) = words_masked(&keyless, shapes);
    (t, n + keys)
}

/// [`credentials_with`] once a text's private keys are masked: its words, as the hook rules mask them.
fn words_masked(text: &str, shapes: bool) -> (String, usize) {
    let out = if shapes {
        crate::hook::redact(text)
    } else {
        crate::hook::redact_known(text)
    };
    if out == text {
        return (out, 0);
    }
    let mut masked = out.split_whitespace();
    let mut kept = String::with_capacity(text.len());
    let mut n = 0;
    let mut word = String::new();
    for c in text.chars().chain(std::iter::once(' ')) {
        if !c.is_whitespace() {
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            let m = masked.next().unwrap_or(&word);
            if m == word || m.replace("[[redacted]]", "[redacted]") == word || never_secret(&word) {
                kept.push_str(&word);
            } else {
                kept.push_str(m);
                n += 1;
            }
            word.clear();
        }
        kept.push(c);
    }
    kept.pop();
    (kept, n)
}

/// A word that holds no credential, whatever names it.
fn never_secret(w: &str) -> bool {
    let w = w.replace("[redacted]", "");
    let core = w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '/');
    core.is_empty()
        || core
            .chars()
            .all(|c| c.is_ascii_digit() || ".,_".contains(c))
        || ["true", "false", "null"].contains(&core)
        || (core.starts_with('/')
            && core.len() < 40
            && core
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "/-_".contains(c)))
}

/// `text` with its personal identifiers replaced by `[card]`, `[ssn]`, `[iban]` and `[phone]`, and what was found.
pub fn redact(text: &str) -> (String, Found) {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut found = Found::default();
    let mut i = 0;
    while i < chars.len() {
        let boundary = i == 0 || !chars[i - 1].is_alphanumeric();
        if boundary && let Some((end, kind)) = candidate(&chars, i) {
            out.push_str(&format!("[{kind}]"));
            found.one(kind);
            i = end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    (out, found)
}

/// The identifier that starts at `i`, if one does: where it ends (exclusive) and its kind.
fn candidate(c: &[char], i: usize) -> Option<(usize, &'static str)> {
    match c[i] {
        '+' => phone(c, i),
        d if d.is_ascii_digit() => digits(c, i),
        l if l.is_ascii_uppercase() => iban(c, i),
        _ => None,
    }
}

/// Whether the char at `end` (or the end of the text) leaves the identifier standing alone.
fn ends_at(c: &[char], end: usize) -> bool {
    end >= c.len() || !c[end].is_alphanumeric()
}

/// The most digits a card holds, and so the most a run is read for: past it nothing can match, and a text of
/// nothing but digits and spaces would otherwise cost a read of the whole run from each of its digit groups.
const MAX_DIGITS: usize = 19;

/// A run of digit groups split by single spaces or dashes, starting at `i`: each group's range. It stops once
/// the groups hold more digits than any identifier does, so its work is bounded whatever the text is.
fn groups(c: &[char], i: usize) -> Vec<(usize, usize)> {
    let mut g = vec![];
    let (mut p, mut total) = (i, 0);
    loop {
        let s = p;
        while p < c.len() && c[p].is_ascii_digit() && p - s <= MAX_DIGITS {
            p += 1;
        }
        if p == s {
            break;
        }
        total += p - s;
        g.push((s, p));
        if total > MAX_DIGITS {
            break;
        }
        if p + 1 < c.len() && (c[p] == ' ' || c[p] == '-') && c[p + 1].is_ascii_digit() {
            p += 1;
        } else {
            break;
        }
    }
    g
}

/// A card or an SSN made of the first groups of the run at `i`: the longest that checks out.
fn digits(c: &[char], i: usize) -> Option<(usize, &'static str)> {
    let g = groups(c, i);
    for e in (0..g.len()).rev() {
        let end = g[e].1;
        if !ends_at(c, end) {
            continue;
        }
        let n: usize = g[..=e].iter().map(|(s, t)| t - s).sum();
        // Only a prefix the right size for a card, or the shape of an SSN, is worth reading the digits of.
        let ssn_shape = e == 2 && [3, 2, 4] == [g[0].1 - g[0].0, g[1].1 - g[1].0, g[2].1 - g[2].0];
        if !(13..=19).contains(&n) && !ssn_shape {
            continue;
        }
        let ds: Vec<u8> = g[..=e]
            .iter()
            .flat_map(|(s, t)| c[*s..*t].iter().map(|d| *d as u8 - b'0'))
            .collect();
        if (13..=19).contains(&n) && luhn(&ds) {
            return Some((end, "card"));
        }
        // 123-45-6789: three groups of 3, 2 and 4 digits, split by dashes only.
        if e == 2
            && [3, 2, 4] == [g[0].1 - g[0].0, g[1].1 - g[1].0, g[2].1 - g[2].0]
            && c[g[0].1] == '-'
            && c[g[1].1] == '-'
            && ssn(&ds)
        {
            return Some((end, "ssn"));
        }
    }
    None
}

fn luhn(d: &[u8]) -> bool {
    let sum: u32 = d
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &x)| {
            let x = x as u32;
            if i % 2 == 1 {
                let y = x * 2;
                if y > 9 { y - 9 } else { y }
            } else {
                x
            }
        })
        .sum();
    // All the same digit (0000 0000 0000 0000) passes the check and is no card.
    sum.is_multiple_of(10) && d.iter().any(|x| *x != d[0])
}

/// Nine digits the SSA could have issued: no area 000, 666 or 900 and up, no group 00, no serial 0000.
fn ssn(d: &[u8]) -> bool {
    let n = |r: std::ops::Range<usize>| d[r].iter().fold(0u32, |a, x| a * 10 + *x as u32);
    let (area, group, serial) = (n(0..3), n(3..5), n(5..9));
    area != 0 && area != 666 && area < 900 && group != 0 && serial != 0
}

/// `+` and 8 to 15 digits, with spaces, dashes, dots and brackets between them.
fn phone(c: &[char], i: usize) -> Option<(usize, &'static str)> {
    let mut p = i + 1;
    let (mut n, mut last_digit) = (0, i);
    // Bounded by digits, not characters: padding a number with spaces doesn't hide it, and a `+` is read only as
    // far as the next character that can't be in a number, so the text is read once however many `+` it holds.
    while p < c.len() && n <= 15 && (c[p].is_ascii_digit() || " -.()".contains(c[p])) {
        if c[p].is_ascii_digit() {
            n += 1;
            last_digit = p;
        }
        p += 1;
    }
    let end = last_digit + 1;
    ((8..=15).contains(&n) && n > 0 && ends_at(c, end)).then_some((end, "phone"))
}

/// An IBAN starting at `i`: `XX99`, then groups of four letters or digits and a last of one to four, with or
/// without a space between them, that pass mod 97.
fn iban(c: &[char], i: usize) -> Option<(usize, &'static str)> {
    if !(c.get(i + 1)?.is_ascii_uppercase()
        && c.get(i + 2)?.is_ascii_digit()
        && c.get(i + 3)?.is_ascii_digit())
    {
        return None;
    }
    let mut p = i;
    let mut chars: Vec<char> = vec![];
    while p < c.len() && chars.len() < 34 {
        if c[p].is_ascii_alphanumeric() && !c[p].is_ascii_lowercase() {
            chars.push(c[p]);
            p += 1;
            // A space between groups of four.
            if chars.len().is_multiple_of(4)
                && p + 1 < c.len()
                && c[p] == ' '
                && c[p + 1].is_ascii_alphanumeric()
            {
                p += 1;
            }
        } else {
            break;
        }
    }
    // The longest prefix that stands alone and checks out.
    for len in (15..=chars.len()).rev() {
        if iban_ok(&chars[..len]) {
            // Where that prefix ends in the text.
            let (mut seen, mut q) = (0, i);
            while seen < len {
                if c[q] != ' ' {
                    seen += 1;
                }
                q += 1;
            }
            if ends_at(c, q) {
                return Some((q, "iban"));
            }
        }
    }
    None
}

fn iban_ok(s: &[char]) -> bool {
    if s.len() < 15 || s.len() > 34 || !s[0].is_ascii_uppercase() || !s[1].is_ascii_uppercase() {
        return false;
    }
    // Move the first four to the end, letters become 10..35, and the number mod 97 is 1.
    let mut rem: u32 = 0;
    for ch in s[4..].iter().chain(&s[..4]) {
        let v = match ch.to_digit(36) {
            Some(v) => v,
            None => return false,
        };
        rem = if v >= 10 {
            (rem * 100 + v) % 97
        } else {
            (rem * 10 + v) % 97
        };
    }
    rem == 1
}
