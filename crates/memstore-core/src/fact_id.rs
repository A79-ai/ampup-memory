//! [`FactId`]: a fact's id, held in 16 bytes when it is a UUID.
//!
//! Nearly every fact id is a random UUID ([`FactId::new_random`]), written as its 36-character lowercase text. Held as
//! a `String`, every decoded fact kept a 24-byte header and a 48-byte allocation for it (a large org holds some 800k
//! facts decoded), and so did each map and set of fact ids a visibility state keeps (the facts retracted, quoted,
//! closed, approved, in conflict). A `FactId` holds such an id as its 16 bytes, inline, and allocates nothing.
//!
//! Any other id (a note's `note:<episode>`, or one written by hand or by an older writer, an uppercase UUID among
//! them) is held as the text it was written as ([`SharedStr`]). Every id therefore reads back as exactly the text it
//! was made from: in the tables and the index (each fact id column holds the same bytes), in JSON (it serializes as
//! that string) and wherever it is printed.
//!
//! It compares, orders and hashes as its text does, across both forms:
//! - **equality** is the text's: a canonical UUID is only ever held as bytes, so two ids are equal exactly when their
//!   texts are;
//! - **order** is the text's (`str`'s byte order), so whatever is sorted by fact id sorts as before. Two UUIDs compare
//!   by their bytes, which for lowercase hex is the same order;
//! - **hash** is the text's (`str`'s `Hash`), so a hash of an id, or of a value holding one, is what it was when the
//!   id was a `String`.
//!
//! It can't lend a `&str` (a UUID has no text to point at) and so isn't `Borrow<str>`: a map or set of fact ids is keyed
//! by `FactId`, and a lookup by text converts the text once ([`FactId::from`]). [`FactId::text`] gives the text on the
//! stack, for a column builder, a query literal or a message.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::str::FromStr;

use crate::SharedStr;

/// A fact's id: a canonical UUID as its 16 bytes, any other id as its text. Read the module docs for how it compares,
/// orders, hashes and serializes (always as its text). 24 bytes, and cheap to clone (a copy, or a count's increment).
#[derive(Clone, PartialEq, Eq)]
pub struct FactId(Repr);

#[derive(Clone, PartialEq, Eq)]
enum Repr {
    /// A UUID written as 36 lowercase hex digits and hyphens (`8-4-4-4-12`): its bytes, in the order its text reads.
    Uuid([u8; 16]),
    /// Any other id, exactly as written. Never a canonical UUID's text (only [`FactId::from`] makes one), so equal
    /// ids are always held alike.
    Text(SharedStr),
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<FactId>() <= 24);

/// Where each of a UUID's 16 bytes sits in its canonical text, as two hex digits: `8-4-4-4-12`, hyphens between.
const DIGITS: [usize; 16] = [0, 2, 4, 6, 9, 11, 14, 16, 19, 21, 24, 26, 28, 30, 32, 34];

/// Each lowercase hex digit's value, by its byte; anything else is `0xff`.
const HEX_VALUE: [u8; 256] = {
    let mut t = [0xff; 256];
    let mut i = 0;
    while i < 16 {
        t[b"0123456789abcdef"[i] as usize] = i as u8;
        i += 1;
    }
    t
};

/// The bytes of `s` if it is a UUID's canonical text (lowercase, hyphenated), and only then: what
/// [`encode`] gives back exactly.
fn canonical_uuid(s: &str) -> Option<[u8; 16]> {
    let s = s.as_bytes();
    if s.len() != 36 || [8, 13, 18, 23].iter().any(|&i| s[i] != b'-') {
        return None;
    }
    let mut out = [0u8; 16];
    // Any digit not lowercase hex sets the high bits.
    let mut bad = 0u8;
    for (o, &d) in out.iter_mut().zip(&DIGITS) {
        let (hi, lo) = (
            HEX_VALUE[usize::from(s[d])],
            HEX_VALUE[usize::from(s[d + 1])],
        );
        bad |= hi | lo;
        *o = (hi << 4) | lo;
    }
    (bad <= 15).then_some(out)
}

/// A UUID's canonical text: lowercase hex, hyphenated `8-4-4-4-12`.
fn encode(b: &[u8; 16]) -> [u8; 36] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [b'-'; 36];
    for (&byte, &d) in b.iter().zip(&DIGITS) {
        out[d] = HEX[usize::from(byte >> 4)];
        out[d + 1] = HEX[usize::from(byte & 15)];
    }
    out
}

impl FactId {
    /// A new random id (a version 4 UUID), as every new fact gets.
    pub fn new_random() -> Self {
        FactId(Repr::Uuid(uuid::Uuid::new_v4().into_bytes()))
    }

    /// The id of an episode's note ([`crate::note_fact`]): `note:<episode>`.
    pub fn note(episode_id: &str) -> Self {
        FactId(Repr::Text(format!("{}:{episode_id}", crate::NOTE).into()))
    }

    /// The id of an episode's note on one of its subjects ([`crate::note_fact_on`]): `note:<episode>@<entity>`.
    pub fn note_on(episode_id: &str, entity: &str) -> Self {
        FactId(Repr::Text(
            format!("{}:{episode_id}@{entity}", crate::NOTE).into(),
        ))
    }

    /// The id the absence check (`absence::handed`) gives the `i`th note it hands over: `handed:<i>`.
    pub fn handed(i: usize) -> Self {
        FactId(Repr::Text(format!("handed:{i}").into()))
    }

    /// The id's text, on the stack: what it reads as everywhere (a column, a query, JSON, a message).
    pub fn text(&self) -> IdText<'_> {
        IdText(match &self.0 {
            Repr::Uuid(b) => TextRepr::Uuid(encode(b)),
            Repr::Text(s) => TextRepr::Text(s.as_str()),
        })
    }

    /// The id's text when it isn't a UUID (a note's `note:<episode>`), as held; None for a UUID. For what checks an
    /// id's form without making a UUID's text.
    pub fn non_uuid(&self) -> Option<&str> {
        match &self.0 {
            Repr::Uuid(_) => None,
            Repr::Text(s) => Some(s.as_str()),
        }
    }

    /// Whether its text starts with `prefix`.
    pub fn starts_with(&self, prefix: &str) -> bool {
        match &self.0 {
            Repr::Uuid(_) => self.text().starts_with(prefix),
            Repr::Text(s) => s.starts_with(prefix),
        }
    }

    /// Whether it is empty (an unset id, as [`Default`] gives).
    pub fn is_empty(&self) -> bool {
        matches!(&self.0, Repr::Text(s) if s.is_empty())
    }

    /// Roughly the heap bytes it holds, shared out among the values holding the same text
    /// ([`SharedStr::heap_share`]): none for a UUID.
    pub fn heap_share(&self) -> usize {
        match &self.0 {
            Repr::Uuid(_) => 0,
            Repr::Text(s) => s.heap_share(),
        }
    }
}

/// The empty id (no fact's: a placeholder until one is set).
impl Default for FactId {
    fn default() -> Self {
        FactId(Repr::Text(SharedStr::default()))
    }
}

/// A [`FactId`]'s text ([`FactId::text`]): a UUID's made on the stack, any other id's borrowed.
pub struct IdText<'a>(TextRepr<'a>);

enum TextRepr<'a> {
    Uuid([u8; 36]),
    Text(&'a str),
}

impl Deref for IdText<'_> {
    type Target = str;
    fn deref(&self) -> &str {
        match &self.0 {
            // Hex digits and hyphens only ([`encode`]).
            TextRepr::Uuid(b) => std::str::from_utf8(b).unwrap_or_default(),
            TextRepr::Text(s) => s,
        }
    }
}

impl AsRef<str> for IdText<'_> {
    fn as_ref(&self) -> &str {
        self
    }
}

impl fmt::Display for IdText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self)
    }
}

impl From<&str> for FactId {
    /// Holds a canonical UUID's text as its bytes, anything else as written.
    fn from(s: &str) -> Self {
        match canonical_uuid(s) {
            Some(b) => FactId(Repr::Uuid(b)),
            None => FactId(Repr::Text(s.into())),
        }
    }
}

impl From<&String> for FactId {
    fn from(s: &String) -> Self {
        FactId::from(s.as_str())
    }
}

impl From<String> for FactId {
    fn from(s: String) -> Self {
        match canonical_uuid(&s) {
            Some(b) => FactId(Repr::Uuid(b)),
            None => FactId(Repr::Text(s.into())),
        }
    }
}

impl From<&SharedStr> for FactId {
    fn from(s: &SharedStr) -> Self {
        match canonical_uuid(s) {
            Some(b) => FactId(Repr::Uuid(b)),
            None => FactId(Repr::Text(s.clone())),
        }
    }
}

impl From<&FactId> for FactId {
    fn from(id: &FactId) -> Self {
        id.clone()
    }
}

impl FromStr for FactId {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(FactId::from(s))
    }
}

impl From<&FactId> for String {
    fn from(id: &FactId) -> Self {
        id.text().to_string()
    }
}

impl From<FactId> for String {
    fn from(id: FactId) -> Self {
        match id.0 {
            Repr::Text(s) => s.into(),
            Repr::Uuid(_) => id.text().to_string(),
        }
    }
}

impl From<&FactId> for serde_json::Value {
    fn from(id: &FactId) -> Self {
        serde_json::Value::String(id.into())
    }
}

impl From<FactId> for serde_json::Value {
    fn from(id: FactId) -> Self {
        serde_json::Value::String(id.into())
    }
}

impl Ord for FactId {
    fn cmp(&self, o: &Self) -> Ordering {
        match (&self.0, &o.0) {
            (Repr::Uuid(a), Repr::Uuid(b)) => a.cmp(b),
            (Repr::Text(a), Repr::Text(b)) => a.as_str().cmp(b.as_str()),
            _ => (*self.text()).cmp(&*o.text()),
        }
    }
}

impl PartialOrd for FactId {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

impl Hash for FactId {
    fn hash<H: Hasher>(&self, h: &mut H) {
        (*self.text()).hash(h)
    }
}

impl PartialEq<str> for FactId {
    fn eq(&self, o: &str) -> bool {
        match &self.0 {
            Repr::Uuid(b) => canonical_uuid(o).as_ref() == Some(b),
            Repr::Text(s) => s.as_str() == o,
        }
    }
}

impl PartialEq<&str> for FactId {
    fn eq(&self, o: &&str) -> bool {
        *self == **o
    }
}

impl PartialEq<String> for FactId {
    fn eq(&self, o: &String) -> bool {
        *self == *o.as_str()
    }
}

impl PartialEq<FactId> for str {
    fn eq(&self, o: &FactId) -> bool {
        *o == *self
    }
}

impl PartialEq<FactId> for &str {
    fn eq(&self, o: &FactId) -> bool {
        *o == **self
    }
}

impl PartialEq<FactId> for String {
    fn eq(&self, o: &FactId) -> bool {
        *o == *self.as_str()
    }
}

impl fmt::Display for FactId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text())
    }
}

impl fmt::Debug for FactId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.text(), f)
    }
}

impl serde::Serialize for FactId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.text())
    }
}

impl<'de> serde::Deserialize<'de> for FactId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(FactId::from)
    }
}

impl schemars::JsonSchema for FactId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        String::schema_name()
    }

    fn json_schema(g: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(g)
    }

    fn inline_schema() -> bool {
        true
    }
}
