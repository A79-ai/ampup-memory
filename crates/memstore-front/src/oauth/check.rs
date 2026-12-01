//! The checks the OAuth routes rest on, kept pure: PKCE, redirect URIs, client ID metadata document URLs, which
//! addresses may be fetched, the resource a token is for.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use base64::Engine;
use sha2::{Digest, Sha256};

/// PKCE S256: `BASE64URL(SHA256(verifier)) == challenge`, with the verifier 43 to 128 unreserved characters.
pub fn pkce_ok(verifier: &str, challenge: &str) -> bool {
    let ok_chars = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
    };
    if !(43..=128).contains(&verifier.len()) || !ok_chars(verifier) {
        return false;
    }
    let digest = Sha256::digest(verifier.as_bytes());
    let want = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    // Not secret (the challenge was public), but compared whole either way.
    want.len() == challenge.len()
        && want
            .bytes()
            .zip(challenge.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// A code challenge as S256 makes one: 43 base64url characters.
pub fn challenge_ok(c: &str) -> bool {
    c.len() == 43
        && c.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The parts of an absolute URL this module needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub scheme: String,
    /// Lower-cased; an IPv6 address without its brackets.
    pub host: String,
    pub port: Option<u16>,
    /// The path and query, as given (at least "/").
    pub path: String,
    pub has_userinfo: bool,
    pub has_fragment: bool,
    pub has_query: bool,
}

impl Url {
    pub fn parse(s: &str) -> Option<Url> {
        if s.len() > 2048 || s.chars().any(|c| c.is_control() || c == ' ') {
            return None;
        }
        let (scheme, rest) = s.split_once("://")?;
        if scheme.is_empty()
            || !scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
        {
            return None;
        }
        let has_fragment = rest.contains('#');
        let rest = rest.split('#').next().unwrap_or("");
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        let has_userinfo = authority.contains('@');
        let hostport = authority.rsplit('@').next().unwrap_or("");
        let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
            let (h, after) = h.split_once(']')?;
            h.parse::<Ipv6Addr>().ok()?;
            let port = match after.strip_prefix(':') {
                Some(p) => Some(p.parse().ok()?),
                None if after.is_empty() => None,
                None => return None,
            };
            (h.to_string(), port)
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), Some(p.parse().ok()?)),
                None => (hostport.to_string(), None),
            }
        };
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-.:".contains(&b))
        {
            return None;
        }
        let path = if path.is_empty() {
            "/".to_string()
        } else if path.starts_with('?') {
            format!("/{path}")
        } else {
            path.to_string()
        };
        Some(Url {
            scheme: scheme.to_ascii_lowercase(),
            host: host.to_ascii_lowercase(),
            port,
            has_query: path.contains('?'),
            path,
            has_userinfo,
            has_fragment,
        })
    }

    pub fn ip(&self) -> Option<IpAddr> {
        self.host.parse().ok()
    }

    /// `localhost`, or a loopback address.
    pub fn is_loopback(&self) -> bool {
        self.host == "localhost" || self.ip().is_some_and(|i| i.is_loopback())
    }

    /// The host as a URL shows it (IPv6 in brackets), with the port where one is given.
    pub fn authority(&self) -> String {
        let h = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match self.port {
            Some(p) => format!("{h}:{p}"),
            None => h,
        }
    }
}

/// A redirect URI a client may register: `https`, or `http` on loopback (MCP: "either localhost or HTTPS"), with no
/// fragment and no user info.
pub fn redirect_uri_ok(s: &str) -> bool {
    match Url::parse(s) {
        Some(u) => {
            !u.has_fragment
                && !u.has_userinfo
                && (u.scheme == "https" || (u.scheme == "http" && u.is_loopback()))
        }
        None => false,
    }
}

/// Whether `asked` (an authorization request's redirect URI) is the `registered` one: an exact match, except that a
/// loopback `http` redirect may name any port (OAuth 2.1 §8.4.2, RFC 8252 §7.3: native apps listen on an ephemeral
/// port, so a fixed registration can't name it).
pub fn redirect_matches(registered: &str, asked: &str) -> bool {
    if registered == asked {
        return true;
    }
    match (Url::parse(registered), Url::parse(asked)) {
        (Some(r), Some(a)) => {
            r.scheme == "http"
                && a.scheme == "http"
                && r.is_loopback()
                && a.ip().is_some_and(|i| i.is_loopback())
                && r.host == a.host
                && r.path == a.path
                && !a.has_fragment
                && !a.has_userinfo
        }
        _ => false,
    }
}

/// A `client_id` that names a client ID metadata document: `https`, a path beyond "/", no dot segments, fragment,
/// user info or query.
pub fn cimd_url(s: &str) -> Result<Url, &'static str> {
    let u = Url::parse(s).ok_or("isn't a URL")?;
    if u.scheme != "https" {
        return Err("isn't https");
    }
    if u.has_userinfo {
        return Err("has a user name or password");
    }
    if u.has_fragment {
        return Err("has a fragment");
    }
    if u.has_query {
        return Err("has a query string");
    }
    if u.path.len() < 2 {
        return Err("has no path");
    }
    if u.path.split('/').any(|seg| seg == "." || seg == "..") {
        return Err("has a dot segment");
    }
    Ok(u)
}

/// An address on the public internet: not loopback, private, link-local, shared (CGNAT), documentation,
/// benchmarking, multicast, reserved or unspecified, also when carried inside an IPv6 address (v4-mapped,
/// v4-compatible, NAT64, 6to4); an IPv6 one only in global unicast (2000::/3).
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let s = v6.segments();
            // NAT64 (64:ff9b::/96, 64:ff9b:1::/48) and 6to4 (2002::/16) carry a v4 address.
            if s[0] == 0x64 && s[1] == 0xff9b {
                let v4 =
                    Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
                return s[2] == 0 && is_public_v4(v4);
            }
            if s[0] == 0x2002 {
                let v4 =
                    Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8);
                return is_public_v4(v4);
            }
            // Global unicast is 2000::/3; anything else (IPv4-translated ::ffff:0:0/96, the rest of ::/8,
            // unique and link local, multicast) is not on the public internet.
            if (s[0] & 0xe000) != 0x2000 {
                return false;
            }
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link-local
                || (s[0] & 0xffc0) == 0xfec0 // site-local (deprecated)
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
                || (s[0] == 0x2001 && s[1] < 0x0200) // IETF protocol assignments (Teredo, ORCHID, ...)
                || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0) // discard-only
                || s[..6].iter().all(|x| *x == 0)) // v4-compatible and the rest of ::/96
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // shared address space (CGNAT)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking
        || o[0] >= 240) // reserved
}

/// The resource a token may be for, as RFC 8707 names it: this server (`base`, e.g. `https://host`) or its MCP
/// endpoint (`base/mcp`), with scheme and host in any case and no trailing slash. None for anything else.
pub fn resource_ok(base: &str, asked: &str) -> bool {
    let norm = |s: &str| -> Option<String> {
        let u = Url::parse(s)?;
        if u.has_fragment || u.has_userinfo || u.has_query {
            return None;
        }
        let path = u.path.trim_end_matches('/');
        Some(format!("{}://{}{}", u.scheme, u.authority(), path))
    };
    match (norm(base), norm(asked)) {
        (Some(b), Some(a)) => a == b || a == format!("{b}/mcp"),
        _ => false,
    }
}

/// `s` percent-encoded for a URL query (everything but unreserved characters).
pub fn pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `uri` with `params` added to its query.
pub fn with_query(uri: &str, params: &[(&str, &str)]) -> String {
    let mut out = uri.to_string();
    let mut sep = if uri.contains('?') { '&' } else { '?' };
    if out.ends_with('?') || out.ends_with('&') {
        sep = '\0';
    }
    for (k, v) in params {
        if sep != '\0' {
            out.push(sep);
        }
        out.push_str(k);
        out.push('=');
        out.push_str(&pct(v));
        sep = '&';
    }
    out
}

/// A string from `application/x-www-form-urlencoded` (`+` is a space).
pub fn form_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len()
                && b[i + 1].is_ascii_hexdigit()
                && b[i + 2].is_ascii_hexdigit() =>
            {
                let hexv = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
                out.push(hexv(b[i + 1]) * 16 + hexv(b[i + 2]));
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Text a client chose (its name) as it may be shown in the `connect` terminal, `devices list` and the browser page:
/// control characters (escape sequences, newlines, C1 codes) and the invisible ones that reorder or hide text
/// (bidirectional overrides, zero-width characters) become single spaces, then at most `max` characters, trimmed.
/// A name can't clear the terminal, draw a line of its own, or pose as another app.
pub fn display_text(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4));
    for c in s.chars() {
        let hidden = c.is_control()
            || matches!(
                c,
                '\u{200b}'..='\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{feff}'
                    | '\u{fff9}'..='\u{fffb}'
            );
        if hidden || c.is_whitespace() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    out.trim_end()
        .chars()
        .take(max)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// HTML-escaped text.
pub fn html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}
