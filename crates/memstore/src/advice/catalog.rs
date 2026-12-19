//! Cache only the parsing of an immutable document for one pinned visibility snapshot.
//! Never cache a reader's list of documents, authorization, routing or serving decisions.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

use anyhow::Result;

use super::{Map, SkillRef};
use crate::{Principal, Session, Store, Vis};

pub(super) fn enabled() -> bool {
    std::env::var("AMPUP_MEMORY_ADVICE_CATALOG_CACHE").as_deref() == Ok("on")
}

// Per parser. Input bytes are a proxy for size, not a bound on parsed heap usage.
const VERSIONS: usize = 64;
const INPUT_BYTES: usize = 8 << 20;

struct Entry<T> {
    // Pointer identity also isolates stores and scopes. Weak prevents address reuse
    // while the entry exists without keeping a retired visibility snapshot alive.
    view: Weak<Vis>,
    id: String,
    bytes: usize,
    value: Arc<T>,
}

struct Cache<T>(Mutex<VecDeque<Entry<T>>>);

impl<T> Cache<T> {
    const fn new() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }

    fn get(&self, session: &Session, id: &str) -> Option<Arc<T>> {
        let view = Arc::downgrade(session.vis_arc());
        let mut entries = self.0.lock().unwrap();
        let pos = entries
            .iter()
            .position(|e| e.view.ptr_eq(&view) && e.id == id)?;
        let entry = entries.remove(pos)?;
        let value = entry.value.clone();
        entries.push_front(entry);
        Some(value)
    }

    fn put(&self, session: &Session, id: &str, bytes: usize, value: Arc<T>) {
        if bytes > INPUT_BYTES {
            return;
        }
        let view = Arc::downgrade(session.vis_arc());
        let mut entries = self.0.lock().unwrap();
        entries.retain(|e| e.view.strong_count() > 0 && !(e.view.ptr_eq(&view) && e.id == id));
        let mut used = bytes;
        entries.retain(|e| {
            used += e.bytes;
            used <= INPUT_BYTES
        });
        entries.truncate(VERSIONS - 1);
        entries.push_front(Entry {
            view,
            id: id.to_owned(),
            bytes,
            value,
        });
    }

    async fn read(
        &self,
        session: &Session,
        store: &Store,
        who: &Principal,
        key: &str,
        parse: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Result<Option<Arc<T>>> {
        // Resolve visibility exactly as Session::document does, even on a warm hit.
        let Some((_, id)) = session.vis().version_at(key, who, None) else {
            return Ok(None);
        };
        if let Some(hit) = self.get(session, id) {
            crate::phases::mark("advice catalog hit");
            return Ok(Some(hit));
        }
        crate::phases::mark("advice catalog miss");
        // No lock across I/O or parsing. Missing bodies and parse failures are never cached.
        let Some(body) = session.episode_body(store, who, id).await? else {
            return Ok(None);
        };
        let Some(value) = parse(&body).map(Arc::new) else {
            return Ok(None);
        };
        self.put(session, id, body.len(), value.clone());
        Ok(Some(value))
    }
}

pub(super) async fn map(
    session: &Session,
    store: &Store,
    who: &Principal,
    space: &super::Space,
) -> Result<Option<Arc<Map>>> {
    if !enabled() {
        return Ok(super::read_map(session, store, who, space)
            .await?
            .map(Arc::new));
    }
    static MAPS: Cache<Map> = Cache::new();
    MAPS.read(session, store, who, &space.map(), |body| {
        serde_json::from_slice(body).ok()
    })
    .await
}

pub(super) async fn index(
    session: &Session,
    store: &Store,
    who: &Principal,
    key: &str,
) -> Result<Option<Arc<Vec<SkillRef>>>> {
    static INDEXES: Cache<Vec<SkillRef>> = Cache::new();
    INDEXES
        .read(session, store, who, key, |body| {
            Some(super::parse_skills(body))
        })
        .await
}
