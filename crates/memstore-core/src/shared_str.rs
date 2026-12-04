//! [`SharedStr`]: an immutable string many facts can hold at once.
//!
//! A fact's predicate, typed columns, source episodes, tags, and a commit's quotes and cites repeat across rows (a large
//! org's 950k facts repeat a small set of predicates, and about three facts cite each episode). Held as a `String` each,
//! every row kept a copy of each, and a 24-byte header per field even when empty. A `SharedStr` is one pointer to
//! one allocation: a decode of a batch of the facts table or of the search index hands equal values the same one
//! ([`crate::decode_facts`]), and it reads like a `&str` everywhere a `String` did.

use std::borrow::Borrow;
use std::fmt;
use std::ops::Deref;

use arcstr::ArcStr;

/// An immutable, cheaply cloned string, compared, hashed, ordered, printed and serialized exactly as the `&str` it
/// holds. One pointer (an option of one too, so a fact's empty fields cost 8 bytes each), to the string's bytes after
/// a 16-byte header (its length and count); the empty string allocates nothing.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SharedStr(ArcStr);

impl SharedStr {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Roughly the bytes its allocation takes, shared out among the values holding it, so that summed over every
    /// holder it counts once (rounded up, never under): its header and bytes, rounded up to the allocator's 16-byte
    /// size classes. Nothing for the empty string (static).
    pub fn heap_share(&self) -> usize {
        match ArcStr::strong_count(&self.0) {
            Some(n) if n > 0 => ((16 + self.0.len()).div_ceil(16) * 16).div_ceil(n),
            _ => 0,
        }
    }
}

impl Deref for SharedStr {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for SharedStr {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl AsRef<[u8]> for SharedStr {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl AsRef<std::ffi::OsStr> for SharedStr {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_str().as_ref()
    }
}

impl Borrow<str> for SharedStr {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SharedStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl fmt::Display for SharedStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&*self.0, f)
    }
}

impl From<&str> for SharedStr {
    fn from(s: &str) -> Self {
        SharedStr(ArcStr::from(s))
    }
}

impl From<&String> for SharedStr {
    fn from(s: &String) -> Self {
        SharedStr(ArcStr::from(s.as_str()))
    }
}

impl From<String> for SharedStr {
    fn from(s: String) -> Self {
        SharedStr(ArcStr::from(s))
    }
}

impl From<&SharedStr> for SharedStr {
    fn from(s: &SharedStr) -> Self {
        s.clone()
    }
}

impl From<Box<str>> for SharedStr {
    fn from(s: Box<str>) -> Self {
        SharedStr(ArcStr::from(s))
    }
}

impl From<std::borrow::Cow<'_, str>> for SharedStr {
    fn from(s: std::borrow::Cow<'_, str>) -> Self {
        SharedStr(ArcStr::from(s.as_ref()))
    }
}

impl From<SharedStr> for String {
    fn from(s: SharedStr) -> Self {
        s.0.to_string()
    }
}

impl From<&SharedStr> for String {
    fn from(s: &SharedStr) -> Self {
        s.0.to_string()
    }
}

impl From<SharedStr> for serde_json::Value {
    fn from(s: SharedStr) -> Self {
        serde_json::Value::String(s.0.to_string())
    }
}

impl From<&SharedStr> for serde_json::Value {
    fn from(s: &SharedStr) -> Self {
        serde_json::Value::String(s.0.to_string())
    }
}

impl PartialEq<str> for SharedStr {
    fn eq(&self, o: &str) -> bool {
        &*self.0 == o
    }
}

impl PartialEq<&str> for SharedStr {
    fn eq(&self, o: &&str) -> bool {
        &*self.0 == *o
    }
}

impl PartialEq<String> for SharedStr {
    fn eq(&self, o: &String) -> bool {
        &*self.0 == o.as_str()
    }
}

impl PartialEq<&String> for SharedStr {
    fn eq(&self, o: &&String) -> bool {
        &*self.0 == o.as_str()
    }
}

impl PartialEq<SharedStr> for str {
    fn eq(&self, o: &SharedStr) -> bool {
        self == &*o.0
    }
}

impl PartialEq<SharedStr> for &str {
    fn eq(&self, o: &SharedStr) -> bool {
        *self == &*o.0
    }
}

impl PartialEq<SharedStr> for String {
    fn eq(&self, o: &SharedStr) -> bool {
        self.as_str() == &*o.0
    }
}

impl PartialEq<SharedStr> for &String {
    fn eq(&self, o: &SharedStr) -> bool {
        self.as_str() == &*o.0
    }
}

impl serde::Serialize for SharedStr {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for SharedStr {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(SharedStr::from)
    }
}
