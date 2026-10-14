//! Which episodes a caller may read, fast.
//!
//! The hierarchy (org chart, teams, roles, account teams, Slack channel membership) lives in the
//! customer's systems. It reaches the engine already flattened into a caller's **closure**: the
//! `groups` on their `Principal`. Episodes carry only a short flat ACL (1-3 entries), never an
//! expanded member list, so a membership change rewrites one caller's closure and no episode.
//!
//! [`AclIndex`] answers "may this closure read this episode" with roaring bitmaps: one bitmap of
//! episode ordinals per ACL entry, and a caller's visible set is the OR of the bitmaps of the
//! entries their closure can match. The result is cached per closure, so after the first request
//! a visibility test is one bit test.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use roaring::RoaringBitmap;

/// The ACL entries a caller can match: `*`, `user:<id>`, `group:<g>`, `role:<r>`. A closure entry
/// `role:<r>` is a held role and never matches a `group:` entry (mirrors `Principal::can_see`).
pub fn tokens_of(user: &str, groups: &[String]) -> Vec<String> {
    let mut t = Vec::with_capacity(groups.len() + 2);
    t.push("*".to_string());
    t.push(format!("user:{user}"));
    for g in groups {
        match g.strip_prefix("role:") {
            Some(r) => t.push(format!("role:{r}")),
            None => t.push(format!("group:{g}")),
        }
    }
    t.sort_unstable();
    t.dedup();
    t
}

/// Cap on cached per-closure bitmaps (a dense one is ~100 KB at 1M episodes); a full cache is dropped whole (they rebuild in microseconds).
const CACHE_MAX: usize = 512;

static NEXT_INDEX: AtomicU64 = AtomicU64::new(1);

/// Episode ordinals and, per ACL entry, the bitmap of episodes it grants. Built once per ledger
/// state (it lives inside the branch's visibility snapshot).
pub struct AclIndex {
    id: u64,
    ordinal: HashMap<String, u32>,
    /// Episode ids by ordinal.
    ids: Vec<String>,
    by_entry: HashMap<String, RoaringBitmap>,
    cache: Mutex<HashMap<Vec<String>, Arc<RoaringBitmap>>>,
}

impl AclIndex {
    pub fn build(acls: &HashMap<String, Vec<String>>) -> Self {
        let mut ordinal = HashMap::with_capacity(acls.len());
        let mut ids = Vec::with_capacity(acls.len());
        let mut by_entry: HashMap<String, RoaringBitmap> = HashMap::new();
        for (i, (episode, acl)) in acls.iter().enumerate() {
            let o = i as u32;
            ordinal.insert(episode.clone(), o);
            ids.push(episode.clone());
            for entry in acl {
                by_entry.entry(entry.clone()).or_default().insert(o);
            }
        }
        AclIndex {
            id: NEXT_INDEX.fetch_add(1, Ordering::Relaxed),
            ordinal,
            ids,
            by_entry,
            cache: Mutex::default(),
        }
    }

    /// Identifies this snapshot, so a caller can memoize its visible set per snapshot.
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn ordinal(&self, episode: &str) -> Option<u32> {
        self.ordinal.get(episode).copied()
    }

    /// The episodes a closure may read, given as its sorted [`tokens_of`].
    pub fn visible(&self, tokens: &[String]) -> Arc<RoaringBitmap> {
        if let Some(b) = self.cache.lock().unwrap().get(tokens) {
            return b.clone();
        }
        let mut seen = RoaringBitmap::new();
        for t in tokens {
            if let Some(b) = self.by_entry.get(t) {
                seen |= b;
            }
        }
        let seen = Arc::new(seen);
        let mut cache = self.cache.lock().unwrap();
        if cache.len() >= CACHE_MAX {
            cache.clear();
        }
        cache.insert(tokens.to_vec(), seen.clone());
        seen
    }

    /// The ids of the episodes in `seen`, when there are at most `max` of them: a narrow reader's whole
    /// visible set, small enough to hand to the search index as a prefilter. `None` for a wide one.
    pub fn ids_if_narrow(&self, seen: &RoaringBitmap, max: usize) -> Option<Vec<String>> {
        (seen.len() <= max as u64)
            .then(|| seen.iter().map(|o| self.ids[o as usize].clone()).collect())
    }

    /// Episodes in the index.
    pub fn len(&self) -> usize {
        self.ordinal.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ordinal.is_empty()
    }
}

/// Membership changes pushed by the customer's systems (IdP/SCIM, account-team, Slack join/leave
/// events), applied on top of whatever groups a caller's token carries. Changes take effect on the
/// caller's next request: no token re-minting, no re-indexing.
#[derive(Default)]
pub struct ClosureStore {
    edits: Mutex<HashMap<String, Edit>>,
    generation: AtomicU64,
    /// Users refused outright (lower-cased: an IdP's casing of an email must not slip past), and the file
    /// they are kept in so a restart doesn't let them back in.
    disabled: Mutex<std::collections::BTreeSet<String>>,
    disabled_file: Option<std::path::PathBuf>,
}

#[derive(Default, Clone, Debug, PartialEq)]
struct Edit {
    add: Vec<String>,
    remove: Vec<String>,
}

impl ClosureStore {
    /// A store whose disabled users are kept in `path` (a JSON list), read now and rewritten on every
    /// change. A file that exists but can't be read is an error: starting without it would let disabled users in.
    pub fn with_disabled_file(path: std::path::PathBuf) -> Result<Self> {
        let disabled = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<Vec<String>>(&text)
                .with_context(|| format!("disabled users file {}", path.display()))?
                .into_iter()
                .map(|u| u.to_lowercase())
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        Ok(ClosureStore {
            disabled: Mutex::new(disabled),
            disabled_file: Some(path),
            ..Default::default()
        })
    }

    /// Whether any of a caller's ids is disabled.
    pub fn any_disabled(&self, ids: &[String]) -> bool {
        let set = self.disabled.lock().unwrap();
        ids.iter().any(|id| set.contains(&id.to_lowercase()))
    }

    /// Refuse (or let back in) every request made as `user`. Kept on disk first when there is a file: a
    /// disable that couldn't be saved is an error, not a silent loss at the next restart.
    pub fn set_disabled(&self, user: &str, disabled: bool) -> Result<()> {
        let mut set = self.disabled.lock().unwrap();
        let mut next = set.clone();
        if disabled {
            next.insert(user.to_lowercase());
        } else {
            next.remove(&user.to_lowercase());
        }
        if let Some(path) = &self.disabled_file {
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_string(&next)?)
                .and_then(|_| std::fs::rename(&tmp, path))
                .with_context(|| format!("save {}", path.display()))?;
        }
        *set = next;
        self.generation.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Groups to add and remove for `user`; a later call replaces the earlier one.
    pub fn set(&self, user: &str, add: Vec<String>, remove: Vec<String>) {
        let mut e = self.edits.lock().unwrap();
        if add.is_empty() && remove.is_empty() {
            e.remove(user);
        } else {
            e.insert(user.to_string(), Edit { add, remove });
        }
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Bumps whenever any caller's closure was edited; a cached principal is only good for the
    /// generation it was made in.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn apply(&self, user: &str, groups: Vec<String>) -> Vec<String> {
        let edits = self.edits.lock().unwrap();
        match edits.get(user) {
            None => groups,
            Some(e) => {
                let mut g: Vec<String> = groups
                    .into_iter()
                    .filter(|g| !e.remove.contains(g))
                    .collect();
                for a in &e.add {
                    if !g.contains(a) {
                        g.push(a.clone());
                    }
                }
                g
            }
        }
    }
}

/// Slack episodes. An episode's ACL names its channel, never its members; membership lives in each
/// member's closure (`closure_entry`), so a join or leave touches one caller and no episode.
pub mod slack {
    /// ACL entries for an episode from a Slack channel. Public channels are readable by the whole
    /// org; private channels, DMs and group DMs by whoever holds that channel in their closure.
    /// The org prefix keeps tenants' channel ids from colliding.
    pub fn episode_acl(org: &str, channel_id: &str, is_private: bool) -> Vec<String> {
        if is_private {
            vec![format!("group:{}", closure_entry(org, channel_id))]
        } else {
            vec![format!("group:{org}")]
        }
    }

    /// The closure entry that holds a member's access to a channel's history.
    pub fn closure_entry(org: &str, channel_id: &str) -> String {
        format!("{org}.slack.{channel_id}")
    }
}
