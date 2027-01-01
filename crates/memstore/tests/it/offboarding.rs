//! Offboarding, end to end, on a real `memstore serve` over HTTP and a local catalog: two orgs, `acme`
//! (team `a1`) and `globex`, filled with memories that each carry a tag no other memory has. Then:
//!
//! - `memstore org export acme` (the operator, through the CLI) and the `/admin` export as acme's admin:
//!   acme's facts, entities and episodes, nothing of globex's, no key or key hash; the admin's holds what acme
//!   shares with all its members, as their reads do, and not what is a single other member's;
//! - callers who must be refused are: globex's admin forgetting an acme member, a plain member forgetting
//!   anyone or exporting, acme's admin deleting acme, acme's admin exporting globex, a service key exporting;
//! - acme's admin demoted in the middle of forgetting carol (after carol is out of acme) deletes nothing of hers
//!   and leaves no tombstone; made an admin again, she runs the forget again and it finishes:
//! - acme's admin forgets carol: her episodes are gone from search, queries and episode reads, through pins taken
//!   before the forget too (a forget wins over a pin), and from every file in the warehouse and the search index;
//!   everyone else's memory stays; a tombstone is in acme's audit and carol no longer belongs to acme; the
//!   feedback she gave (a vote and a served-fact check's flag in her session) and others' feedback on the facts of
//!   her episodes leave every tally and every file, while others' feedback on the rest stays; she is no longer
//!   written down as a recent reader of acme's or a1's Home (Bob, who stays, still is), nor is anyone once acme is
//!   deleted;
//! - the operator clears an org's memory (`clear_org`, its name repeated) and keeps the org: its admin and
//!   another org's are refused and an unconfirmed clear changes nothing; after it nothing of the org's memory is
//!   read or stored (its team's included, which the server held in its cache when the clear landed, keeping every
//!   other org's), and its admin still signs in and writes to it;
//! - initech's admin deletes its team t1 and its memory (`purge_team`, the team's name repeated): a plain member and
//!   another org's admin are refused and an unconfirmed purge changes nothing; after it t1 made again holds nothing
//!   of the old t1, a session held from before the purge included, no file holds it, and initech's memory stays;
//! - an org deleted only in the directory (a delete that stopped halfway) can't be created again until
//!   `org delete` is run again, which finishes it;
//! - `memstore org delete acme --confirm acme` (the operator): acme's key and people are refused, its
//!   tags are in no file under the warehouse or the index (nor the context its admin wrote for it and its team, which
//!   the directory's log and a snapshot held: the snapshot taken after agrees with the log), its rows are gone from
//!   the audit and key usage tables, and stay gone when a server that heard of the delete late flushes what it held for acme (or for
//!   acme created again since), and globex is untouched; the delete's process removes the local copies of acme's
//!   index vectors (the rerank's, every layout's) and no other; all along the server's maintenance window compacts the ledger, and
//!   a compaction after the delete leaves no ledger file naming acme's scopes;
//! - on a catalog that can't rename a table, put a second table at one location, or delete a purged table's
//!   files (as some REST catalogs can't), a forget and a delete are refused before anything changes.

use crate::local_serve::bound;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use iceberg::table::Table;
use iceberg::{Catalog, NamespaceIdent, TableCommit, TableCreation, TableIdent};
use memstore::audit::{Entry, Kind};
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::people::directory::{Actor, Directory, Event};
use memstore::server::{Options, serve_with};
use memstore::{AclTarget, Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const CLIENT_ID: &str = "memstore-cli";
const ADMIN_KEY: &str = "msk_platform_admin_for_offboarding";
const ALICE_FILE_KEY: &str = "msk_plain_file_key_in_alices_name";

/// The server's catalog, which, once armed, demotes alice from acme's admins right after the directory commit
/// that takes carol out of acme: an admin demoted between a forget's removal and the deletion that follows it.
/// And, once `rewrite` holds a scope and a recent reader, writes that reader back into the scope's readers file on
/// the first commit after the reader is no longer in it: a server that read the directory before a forget's removal,
/// writing its readers after the forget swept that scope.
/// And, once `leaves` holds a removal, makes it right after the next commit of session rows to its org: a person
/// removed while their rows were being committed. The next look at that org's tables then panics, once: the forget
/// those rows need, cut short.
/// And, once `compacts` holds a table's name and a number, compacts the table right after that many loads of it, as
/// another server would: the table handed out names files that are gone by then.
/// And, once `holds` holds a namespace, its next listing of tables waits (a purge about to delete them); once
/// `refuses` does, its next drop of a table fails. And, once `stalls` does, the first directory commit after that
/// namespace is dropped waits; once `gone` does, the drop of the namespace itself, before it answers; once `absent`
/// does, the next look for that namespace that doesn't find it. And, once `after` holds one, runs what it holds right
/// after the next drop of a table of that namespace.
/// And, once `resends` is set, writes a record again as a purge comes to a table ([`Resend`]).
/// And, once `waits` holds a table's name, says when it is next loaded, and loads it only when told to go on.
/// And, once `loses` holds another org, the next commit of the ledger lands and is answered as refused, once the ledger
/// was compacted and that org committed enough for the table to show it no more.
/// And, while `fails` holds a table, no load of it is answered; once `unheard` does, its next update is made, and answered
/// as if it had failed.
/// And, once `before` holds a table and some work, does the work before each of its next updates of that table, or once
/// the ledger's update that lists a commit of a scope is made.
struct DemoteMidForget {
    inner: Arc<dyn Catalog>,
    /// The demotion's writer, straight on `inner`.
    store: Store,
    armed: Arc<AtomicBool>,
    rewrite: Arc<std::sync::Mutex<Option<(Scope, memstore::recent_readers::RecentReader)>>>,
    leaves: std::sync::Mutex<Option<Event>>,
    panics: std::sync::Mutex<Option<NamespaceIdent>>,
    compacts: std::sync::Mutex<Option<(&'static str, usize)>>,
    holds: std::sync::Mutex<Option<Held>>,
    refuses: std::sync::Mutex<Option<NamespaceIdent>>,
    stalls: std::sync::Mutex<Option<Held>>,
    /// The table whose update waits, and how many of its updates from now that is.
    late: std::sync::Mutex<Option<(&'static str, usize, Held)>>,
    /// The table whose next rewrite waits once its files are swapped, before the update that did it answers.
    made: std::sync::Mutex<Option<(&'static str, Held)>>,
    dropped: AtomicBool,
    resends: std::sync::Mutex<Option<Resend>>,
    gone: std::sync::Mutex<Option<Held>>,
    absent: std::sync::Mutex<Option<Held>>,
    after: std::sync::Mutex<Option<(NamespaceIdent, After)>>,
    waits: std::sync::Mutex<Option<(&'static str, Said, Told)>>,
    loses: std::sync::Mutex<Option<Scope>>,
    /// The table whose next update lands and is answered as unavailable, with the table renamed aside by then.
    aside: std::sync::Mutex<Option<TableIdent>>,
    before: std::sync::Mutex<Option<Before>>,
    fails: std::sync::Mutex<Option<TableIdent>>,
    unheard: std::sync::Mutex<Option<TableIdent>>,
}

type After = Box<dyn FnOnce() + Send>;

/// Where a rewrite by renaming keeps table `t` while it writes the new one.
fn set_aside(t: &TableIdent) -> TableIdent {
    TableIdent::new(t.namespace().clone(), format!("{}__old", t.name()))
}

/// What waits on namespace `ns`: `reached` as it starts to, until `go`.
struct Held {
    ns: NamespaceIdent,
    reached: tokio::sync::oneshot::Sender<()>,
    go: tokio::sync::oneshot::Receiver<()>,
}

/// `record`, with a new fact and a new span of it, committed to acme `times` times: each once the facts were rewritten,
/// as `before` is loaded for the `nth` time after.
struct Resend {
    record: Episode,
    before: &'static str,
    nth: usize,
    loads: usize,
    times: usize,
    rewritten: bool,
    /// A fact of it alone, as an extraction of it writes.
    fact_alone: bool,
    /// Its text, put again as the purge begins: the sender's row comes later, before the episodes' rewrite commits.
    text_first: Option<PathBuf>,
}

/// Commits `episodes` to acme with a fact of `record` that holds `tag`. Whether they landed: of a person whose forget is
/// under way, they are refused.
async fn with_fact(store: &Store, record: &Episode, tag: &str, episodes: &[Episode]) -> bool {
    let acme = Scope::org("acme").unwrap();
    let mut fact = Fact::new("deal:again", "says", &format!("{tag}fact")).from_episodes(&[record]);
    fact.valid_from = record.occurred_at;
    let landed = store.commit(&acme, "test", episodes, &[fact]).await;
    if let Err(e) = &landed {
        let theirs = record.source.contains("remember_memory:carol");
        assert!(
            theirs && e.to_string().contains("nothing was saved"),
            "{e:#}"
        );
    }
    landed.is_ok()
}

/// Commits `record` to acme with a fact and a span of it that hold `tag`.
async fn with_fact_and_span(store: &Store, record: &Episode, tag: &str) {
    let acme = Scope::org("acme").unwrap();
    if !with_fact(store, record, tag, std::slice::from_ref(record)).await {
        return;
    }
    let span = memstore::otel_spans::SpanRow {
        trace_id: "ab".repeat(16).into(),
        span_id: format!("{tag}span").into(),
        episode: record.episode_id.clone().into(),
        span: "{}".into(),
        ..Default::default()
    };
    store.write_otel_spans(&acme, &[span]).await.unwrap();
}

/// Told once what waits is there, and what lets it go on.
pub(crate) type Pause = (Told, Said);
type Said = tokio::sync::oneshot::Sender<()>;
type Told = tokio::sync::oneshot::Receiver<()>;

/// The table, how many of its updates are left, and the work done before each ([`DemoteMidForget`]), or after the one
/// that lists a commit of the scope `lists` names, one update of the table made at a time until then.
struct Before {
    table: TableIdent,
    left: usize,
    lists: Option<(Scope, Arc<tokio::sync::Mutex<()>>)>,
    work: Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>,
}

impl DemoteMidForget {
    fn on(catalog: Arc<dyn Catalog>) -> Arc<DemoteMidForget> {
        Arc::new(DemoteMidForget {
            store: Store::new(catalog.clone()),
            inner: catalog,
            armed: Default::default(),
            rewrite: Default::default(),
            leaves: Default::default(),
            panics: Default::default(),
            compacts: Default::default(),
            refuses: Default::default(),
            aside: Default::default(),
            before: Default::default(),
            fails: Default::default(),
            unheard: Default::default(),
            holds: Default::default(),
            stalls: Default::default(),
            dropped: Default::default(),
            resends: Default::default(),
            late: Default::default(),
            made: Default::default(),
            gone: Default::default(),
            absent: Default::default(),
            after: Default::default(),
            waits: Default::default(),
            loses: Default::default(),
        })
    }

    /// Does `work` before each of the next `left` updates of `ns`'s table `name`.
    fn before<F>(
        &self,
        ns: &str,
        name: &str,
        left: usize,
        work: impl Fn() -> F + Send + Sync + 'static,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        *self.before.lock().unwrap() = Some(Before {
            table: TableIdent::new(NamespaceIdent::new(ns.to_string()), name.to_string()),
            left,
            lists: None,
            work: Arc::new(move || Box::pin(work())),
        });
    }

    /// Does `work` once the ledger lists the next commit of `scope`, before that update is answered. Whatever else the
    /// ledger's updates do meanwhile, a compaction's among them, doesn't count.
    fn once_listed(self: &Arc<Self>, scope: &Scope, work: impl Fn(&Self) + Send + Sync + 'static) {
        let of = Arc::downgrade(self);
        self.before(memstore::SYSTEM_NS, memstore::LEDGER, 1, move || {
            work(&of.upgrade().unwrap());
            async {}
        });
        self.before.lock().unwrap().as_mut().unwrap().lists =
            Some((scope.clone(), Default::default()));
    }

    /// Does `work` once the next forget of an episode of `scope` is listed in the ledger ([`Self::once_listed`]): a
    /// forget alone writes episodes here.
    fn once_forgotten(
        self: &Arc<Self>,
        scope: &Scope,
        work: impl Fn(&Self) + Send + Sync + 'static,
    ) {
        let (of, on, work) = (Arc::downgrade(self), scope.clone(), Arc::new(work));
        self.before(&scope.namespace(), memstore::EPISODES, 1, move || {
            let work = work.clone();
            of.upgrade().unwrap().once_listed(&on, move |h| work(h));
            async {}
        });
    }

    /// The scope a commit of which is waited for ([`Self::once_listed`]) and how many the ledger lists, where `id` is the
    /// ledger: no other update of it is made until what comes with it is let go of.
    async fn waited(
        &self,
        id: &TableIdent,
    ) -> Option<(Scope, usize, tokio::sync::OwnedMutexGuard<()>)> {
        let lists = || {
            let before = self.before.lock().unwrap();
            let waits = before.as_ref().filter(|b| b.table == *id);
            waits?.lists.clone()
        };
        let turn = lists()?.1.lock_owned().await;
        let (scope, _) = lists()?;
        let rows = self.store.ledger_rows(&scope).await.unwrap();
        Some((scope, rows.len(), turn))
    }

    /// Whether every update [`DemoteMidForget::before`] waited for was made.
    fn did(&self) -> bool {
        self.before.lock().unwrap().is_none()
    }
}

impl std::fmt::Debug for DemoteMidForget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DemoteMidForget")
    }
}

#[async_trait::async_trait]
impl Catalog for DemoteMidForget {
    async fn list_namespaces(
        &self,
        parent: Option<&NamespaceIdent>,
    ) -> iceberg::Result<Vec<NamespaceIdent>> {
        self.inner.list_namespaces(parent).await
    }
    async fn create_namespace(
        &self,
        ns: &NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<iceberg::Namespace> {
        self.inner.create_namespace(ns, props).await
    }
    async fn get_namespace(&self, ns: &NamespaceIdent) -> iceberg::Result<iceberg::Namespace> {
        self.inner.get_namespace(ns).await
    }
    async fn namespace_exists(&self, ns: &NamespaceIdent) -> iceberg::Result<bool> {
        let there = self.inner.namespace_exists(ns).await?;
        let held = self
            .absent
            .lock()
            .unwrap()
            .take_if(|h| !there && h.ns == *ns);
        if let Some(h) = held {
            let _ = h.reached.send(());
            let _ = h.go.await;
        }
        Ok(there)
    }
    async fn update_namespace(
        &self,
        ns: &NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        self.inner.update_namespace(ns, props).await
    }
    async fn drop_namespace(&self, ns: &NamespaceIdent) -> iceberg::Result<()> {
        self.inner.drop_namespace(ns).await?;
        if self
            .stalls
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|h| h.ns == *ns)
        {
            self.dropped.store(true, Ordering::SeqCst);
        }
        let held = self.gone.lock().unwrap().take_if(|h| h.ns == *ns);
        if let Some(h) = held {
            let _ = h.reached.send(());
            let _ = h.go.await;
        }
        Ok(())
    }
    async fn list_tables(&self, ns: &NamespaceIdent) -> iceberg::Result<Vec<TableIdent>> {
        let held = self.holds.lock().unwrap().take_if(|h| h.ns == *ns);
        if let Some(h) = held {
            let _ = h.reached.send(());
            let _ = h.go.await;
        }
        self.inner.list_tables(ns).await
    }
    async fn create_table(
        &self,
        ns: &NamespaceIdent,
        creation: TableCreation,
    ) -> iceberg::Result<Table> {
        self.inner.create_table(ns, creation).await
    }
    async fn load_table(&self, table: &TableIdent) -> iceberg::Result<Table> {
        let again = {
            let mut resends = self.resends.lock().unwrap();
            let comes = |r: &&mut Resend| r.rewritten && r.times > 0 && r.before == table.name();
            resends.as_mut().filter(comes).and_then(|r| {
                r.loads += 1;
                (r.loads == r.nth).then(|| {
                    (r.rewritten, r.loads, r.times) = (false, 0, r.times - 1);
                    (r.record.clone(), r.times, r.fact_alone)
                })
            })
        };
        if let Some((record, n, fact_alone)) = again {
            let tag = format!("xqagain{n}x");
            match fact_alone {
                true => _ = with_fact(&self.store, &record, &tag, &[]).await,
                false => with_fact_and_span(&self.store, &record, &tag).await,
            }
        }
        let held = {
            let mut waits = self.waits.lock().unwrap();
            waits.take_if(|(name, ..)| *name == table.name())
        };
        if let Some((_, said, told)) = held {
            let _ = said.send(());
            let _ = told.await;
        }
        if self.fails.lock().unwrap().as_ref() == Some(table) {
            let kind = iceberg::ErrorKind::Unexpected;
            return Err(iceberg::Error::new(kind, "refused, for now"));
        }
        let loaded = self.inner.load_table(table).await?;
        let due = {
            let mut compacts = self.compacts.lock().unwrap();
            if let Some((name, left)) = compacts.as_mut()
                && *name == table.name()
            {
                *left -= 1;
            }
            compacts.take_if(|(_, left)| *left == 0)
        };
        if let Some((name, _)) = due {
            let ns = table.namespace().to_url_string();
            let scope = ns
                .strip_prefix("memory_org_")
                .map(|org| Scope::org(org).unwrap());
            let quiet = &memstore::offboard::quiet;
            self.store
                .rewrite_in(scope.as_ref(), name, true, None, quiet)
                .await
                .unwrap();
        }
        Ok(loaded)
    }
    async fn drop_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        let refused = self
            .refuses
            .lock()
            .unwrap()
            .take_if(|ns| *ns == table.namespace);
        if refused.is_some() {
            return Err(iceberg::Error::new(
                iceberg::ErrorKind::Unexpected,
                "refused, once",
            ));
        }
        self.inner.drop_table(table).await?;
        let mut after = self.after.lock().unwrap();
        if let Some((_, then)) = after.take_if(|(ns, _)| *ns == table.namespace) {
            then();
        }
        Ok(())
    }
    async fn purge_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        self.inner.purge_table(table).await
    }
    async fn table_exists(&self, table: &TableIdent) -> iceberg::Result<bool> {
        let due = {
            let mut panics = self.panics.lock().unwrap();
            panics.take_if(|ns| *ns == table.namespace).is_some()
        };
        assert!(!due, "a forget cut short, once");
        self.inner.table_exists(table).await
    }
    async fn rename_table(&self, src: &TableIdent, dest: &TableIdent) -> iceberg::Result<()> {
        self.inner.rename_table(src, dest).await
    }
    async fn register_table(&self, table: &TableIdent, location: String) -> iceberg::Result<Table> {
        self.inner.register_table(table, location).await
    }
    async fn update_table(&self, commit: TableCommit) -> iceberg::Result<Table> {
        let work = {
            let mut before = self.before.lock().unwrap();
            let of = |b: &&mut Before| b.table == *commit.identifier() && b.lists.is_none();
            let due = before.as_mut().filter(of);
            let work = due.map(|b| {
                b.left -= 1;
                b.work.clone()
            });
            before.take_if(|b| b.left == 0);
            work
        };
        if let Some(work) = work {
            work().await;
        }
        let id = commit.identifier();
        let directory =
            id.namespace().to_url_string() == "memory_system" && id.name() == "directory";
        let rows = (id.name() == memstore::QA_LOG).then(|| id.namespace().clone());
        let late = {
            let mut late = self.late.lock().unwrap();
            if let Some((name, left, h)) = late.as_mut()
                && *name == id.name()
                && h.ns == *id.namespace()
            {
                *left -= 1;
            }
            late.take_if(|(_, left, _)| *left == 0)
        };
        if let Some((_, _, held)) = late {
            let _ = held.reached.send(());
            let _ = held.go.await;
        }
        if directory && self.dropped.swap(false, Ordering::SeqCst) {
            let held = self.stalls.lock().unwrap().take().unwrap();
            let _ = held.reached.send(());
            let _ = held.go.await;
        }
        if id.name() == memstore::FACTS
            && let Some(r) = self.resends.lock().unwrap().as_mut()
        {
            r.rewritten = true;
            if let Some(body) = &r.text_first {
                let body = std::fs::File::options().write(true).open(body).unwrap();
                body.set_modified(std::time::SystemTime::now()).unwrap();
            }
        }
        let comes = |r: &&mut Resend| r.rewritten && r.times > 0 && r.text_first.is_some();
        let again = (id.name() == memstore::EPISODES)
            .then(|| {
                let mut resends = self.resends.lock().unwrap();
                resends.as_mut().filter(comes).map(|r| {
                    r.times -= 1;
                    r.record.clone()
                })
            })
            .flatten();
        if let Some(record) = again {
            with_fact_and_span(&self.store, &record, "xqagain0x").await;
        }
        // The swap is the update that names the files it replaces, for the sweep that follows.
        let sweeps = |t: &Table| {
            t.metadata()
                .properties()
                .get("memstore.sweep-from")
                .cloned()
        };
        let id = commit.identifier().clone();
        let waits = {
            let made = self.made.lock().unwrap();
            (made.as_ref()).is_some_and(|(name, h)| *name == id.name() && h.ns == *id.namespace())
        };
        let before = match waits {
            true => sweeps(&self.inner.load_table(&id).await?),
            false => None,
        };
        let mut lost = self.unheard.lock().unwrap().take_if(|t| *t == id).is_some();
        let waited = self.waited(&id).await;
        let table = self.inner.update_table(commit).await?;
        if let Some((scope, were, _turn)) = waited
            && self.store.ledger_rows(&scope).await.unwrap().len() > were
        {
            let due = self.before.lock().unwrap().take_if(|b| b.lists.is_some());
            if let Some(b) = due {
                (b.work)().await;
            }
            lost |= self.unheard.lock().unwrap().take_if(|t| *t == id).is_some();
        }
        let aside = self.aside.lock().unwrap().take_if(|t| *t == id);
        if let Some(t) = aside {
            self.inner.rename_table(&t, &set_aside(&t)).await?;
            return Err(iceberg::Error::new(
                iceberg::ErrorKind::Unexpected,
                "the answer was lost, status: 503 Service Unavailable",
            ));
        }
        let loses = match id.name() == "ledger" {
            true => self.loses.lock().unwrap().take(),
            false => None,
        };
        if let Some(other) = loses {
            let quiet = &memstore::offboard::quiet;
            self.store.compact_ledger(quiet).await.unwrap().unwrap();
            for n in 0..12 {
                let e = Episode::new(&format!("note:{n}"), b"another org's", &["*"]);
                self.store.commit(&other, "test", &[e], &[]).await.unwrap();
            }
            return Err(iceberg::Error::new(
                iceberg::ErrorKind::CatalogCommitConflicts,
                "refused: the answer was lost",
            ));
        }
        let swapped = waits && sweeps(&table).is_some_and(|now| Some(now) != before);
        let made = swapped.then(|| self.made.lock().unwrap().take()).flatten();
        if let Some((_, held)) = made {
            let _ = held.reached.send(());
            let _ = held.go.await;
        }
        if lost {
            let kind = iceberg::ErrorKind::Unexpected;
            return Err(iceberg::Error::new(kind, "made, its answer lost"));
        }
        if let Some(ns) = rows {
            let removal = self
                .leaves
                .lock()
                .unwrap()
                .take_if(|e| Scope::org(&e.org).unwrap().namespace() == ns.to_url_string());
            if let Some(e) = removal {
                self.store.append_directory(&[e]).await.unwrap();
                *self.panics.lock().unwrap() = Some(ns);
            }
        }
        let late = self.rewrite.lock().unwrap().clone();
        if let Some((scope, reader)) = late {
            let mut now = self.store.recent_readers(&scope).await.unwrap();
            if !now.iter().any(|r| r.user == reader.user)
                && self.rewrite.lock().unwrap().take().is_some()
            {
                now.push(reader);
                self.store.put_recent_readers(&scope, now).await.unwrap();
            }
        }
        if directory && self.armed.load(Ordering::SeqCst) {
            let dir = Directory::fresh(&self.store).await.unwrap();
            let carol_out = dir
                .orgs
                .get("acme")
                .is_some_and(|o| !o.members.contains_key("carol@acme.com"));
            if carol_out && self.armed.swap(false, Ordering::SeqCst) {
                let mut demote = Event::new("svc:platform", "member.add", "acme");
                demote.user = Some("alice@acme.com".into());
                demote.role = Some("member".into());
                self.store.append_directory(&[demote]).await.unwrap();
            }
        }
        Ok(table)
    }
}

/// A person's ID token from the stand-in identity provider.
fn id_token(issuer: &str, user: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("k1".into());
    jsonwebtoken::encode(
        &header,
        &json!({"iss": issuer, "aud": CLIENT_ID, "sub": format!("sub-{user}"), "email": user,
                "email_verified": true, "iat": now, "exp": now + 3600}),
        &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("../fixtures/idp_key.pem"))
            .unwrap(),
    )
    .unwrap()
}

/// The identity provider's public side: OpenID discovery and its signing key.
async fn start_idp() -> String {
    // Bound here, not picked and then re-bound: a test running alongside could take a port in between.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let issuer = format!("http://127.0.0.1:{port}");
    let iss = issuer.clone();
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let iss = iss.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        let iss = iss.clone();
                        async move {
                            let body = match req.uri().path() {
                                "/.well-known/openid-configuration" => json!({
                                    "issuer": iss, "authorization_endpoint": format!("{iss}/authorize"),
                                    "token_endpoint": format!("{iss}/token"), "jwks_uri": format!("{iss}/jwks"),
                                }),
                                "/jwks" => {
                                    json!({"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256",
                                    "n": include_str!("../fixtures/idp_key.n").trim(), "e": "AQAB"}]})
                                }
                                _ => json!({"error": "unsupported"}),
                            };
                            Ok::<_, hyper::Error>(
                                hyper::Response::builder()
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body.to_string())))
                                    .unwrap(),
                            )
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    issuer
}

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

/// A POST with `bearer`: the HTTP status and the raw answer.
async fn post(url: &str, bearer: &str, body: &Value) -> (u16, String) {
    let r = CLIENT
        .post(url)
        .bearer_auth(bearer)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

/// `/admin` as `bearer`.
async fn admin_as(s: &str, bearer: &str, req: Value) -> (u16, String) {
    post(&format!("{s}/admin"), bearer, &req).await
}

/// `/admin` as the operator; must succeed.
async fn admin(s: &str, req: Value) -> Value {
    let (status, body) = admin_as(s, ADMIN_KEY, req.clone()).await;
    assert_eq!(status, 200, "{req}: {body}");
    serde_json::from_str(&body).unwrap()
}

/// The `memstore` binary with its own config dir.
fn memstore(home: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ampup-memory"))
        .args(args)
        .env_remove("AMPUP_MEMORY_CALLER_IDENTITY")
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env("AMPUP_MEMORY_CONFIG_DIR", home)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `remember_memory` over MCP as `bearer` into the selection `sel`: the new episode's id.
async fn remember(s: &str, sel: &str, bearer: &str, text: &str) -> String {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "remember_memory", "arguments": {"source": "notes", "body": text, "for": "team"}}});
    let (_, raw) = post(&format!("{s}/mcp{sel}"), bearer, &call).await;
    let v: Value = serde_json::from_str(&raw).unwrap();
    let t = v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(t.contains("remembered in"), "{raw}");
    t.split("episode ")
        .nth(1)
        .and_then(|t| t.split(',').next())
        .unwrap()
        .to_string()
}

/// Everything `bearer` gets back from every read path of selection `sel`: search, facts and passage
/// queries, and the episodes `ids`, as one text. `None` when the selection is refused.
async fn reads(s: &str, sel: &str, bearer: &str, ids: &[&str]) -> Option<String> {
    let mut out = String::new();
    let mut paths = vec![
        ("/search", json!({"data": [[0, "owner note deal", 50, -1]]})),
        (
            "/query",
            json!({"data": [[0, {"find": "facts", "time": "all", "limit": 500}]]}),
        ),
        (
            "/query",
            json!({"data": [[0, {"find": "passages", "text": "note owner", "limit": 100}]]}),
        ),
        // The named metrics' answers (kept between reads) and the facts they cite.
        (
            "/query",
            json!({"data": [[0, {"find": "metrics", "include": ["evidence"], "limit": 500}]]}),
        ),
    ];
    for id in ids {
        paths.push(("/episode", json!({"data": [[0, id]]})));
    }
    for (path, body) in paths {
        let (status, text) = post(&format!("{s}{path}{sel}"), bearer, &body).await;
        if status == 401 || status == 403 {
            return None;
        }
        // A query this memory can't answer (named metrics without a schema) is the caller's mistake: a 400.
        assert!(
            status == 200 || (path == "/query" && status == 400 && text.contains("no schema")),
            "{path}{sel}: {status} {text}"
        );
        out.push_str(&text);
    }
    // The Explorer's deals, kept per reader by memory state (twice: the second from what was kept): a deal whose
    // facts went is gone from them.
    for _ in 0..2 {
        let ls = json!({"op": "ls", "path": ["entities", "deal"]});
        let (status, text) = post(&format!("{s}/browse{sel}"), bearer, &ls).await;
        if status == 401 || status == 403 {
            return None;
        }
        assert!(status == 200 || status == 404, "/browse{sel}: {text}");
        out.push_str(&text);
    }
    let call = |name: &str, args: Value| json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}});
    let mut tools = vec![call("search_memory", json!({"query": "owner note deal"}))];
    for id in ids {
        tools.push(call("get_episode", json!({"episode_id": id})));
    }
    for c in tools {
        let (status, text) = post(&format!("{s}/mcp{sel}"), bearer, &c).await;
        if status == 401 || status == 403 {
            return None;
        }
        out.push_str(&text);
    }
    Some(out)
}

/// Waits until `check` holds for what `bearer` reads (within the servers' staleness window).
async fn until(
    s: &str,
    sel: &str,
    bearer: &str,
    ids: &[&str],
    what: &str,
    check: impl Fn(&Option<String>) -> bool,
) {
    let t = Instant::now();
    loop {
        let got = reads(s, sel, bearer, ids).await;
        if check(&got) {
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "{what}: {got:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Every file under `root` whose bytes hold `tag` (a data file's rows uncompressed: [`crate::stored_bytes`]).
pub(crate) fn files_with(root: &Path, tag: &str) -> Vec<PathBuf> {
    files_with_bytes(root, tag.as_bytes())
}

/// Every file under `root` whose bytes hold `tag`, as [`files_with`]; with an empty one, every file.
fn files_with_bytes(root: &Path, tag: &[u8]) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Some(bytes) = crate::stored_bytes(&p)
                && (tag.is_empty() || bytes.windows(tag.len()).any(|w| w == tag))
            {
                out.push(p);
            }
        }
    }
    out
}

/// `bearer`'s Home in selection `sel`, every part waited for: refused, its status and text.
async fn home_of(s: &str, sel: &str, bearer: &str) -> Result<Value, (u16, String)> {
    let parts = [
        "counts",
        "week",
        "lessons",
        "branches",
        "activity",
        "proposals",
        "conflicts",
        "dream",
        "schema",
    ];
    let ask = json!({"op": "home", "parts": parts});
    match post(&format!("{s}/browse{sel}"), bearer, &ask).await {
        (200, text) => Ok(serde_json::from_str(&text).unwrap()),
        refused => Err(refused),
    }
}

/// `bearer`'s Home as the server keeps it for them (`kept`: answered from their last answer), with number `at` in it.
async fn kept_home(s: &str, sel: &str, bearer: &str, at: &str) -> u64 {
    let t = Instant::now();
    loop {
        let h = home_of(s, sel, bearer).await.unwrap();
        if h["kept"].is_object()
            && let Some(n) = h.pointer(at).and_then(Value::as_u64)
        {
            return n;
        }
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "no Home with {at} kept: {h}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// What `bearer` reads in selection `sel` that answers with facts: `/search` for `query` (its graph rows), then the
/// facts listing (`/browse`'s `facts`, every fact they may read). A search answers with the episodes facts cite, not
/// the facts, so the listing is where a fact they may read is always found.
async fn fact_reads(s: &str, sel: &str, bearer: &str, query: &str) -> Vec<Value> {
    let (status, text) = post(
        &format!("{s}/search{sel}"),
        bearer,
        &json!({"data": [[0, query, 50]]}),
    )
    .await;
    assert_eq!(status, 200, "/search{sel}: {text}");
    let listing = json!({"op": "facts", "limit": 500});
    let (status, listed) = post(&format!("{s}/browse{sel}"), bearer, &listing).await;
    assert_eq!(status, 200, "/browse{sel}: {listed}");
    [text, listed]
        .iter()
        .map(|t| serde_json::from_str(t).unwrap())
        .collect()
}

/// The facts `bearer` is served in selection `sel` ([`fact_reads`]), by the value each holds.
async fn hits(s: &str, sel: &str, bearer: &str, query: &str) -> HashMap<String, Value> {
    fn walk(v: &Value, out: &mut HashMap<String, Value>) {
        match v {
            Value::Object(o) if o.contains_key("fact_id") => {
                let value = o.get("value").and_then(Value::as_str).unwrap_or_default();
                out.insert(value.into(), v.clone());
            }
            Value::Object(o) => o.values().for_each(|v| walk(v, out)),
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = HashMap::new();
    for v in fact_reads(s, sel, bearer, query).await {
        walk(&v, &mut out);
    }
    out
}

/// Every fact value `bearer` is served in selection `sel` ([`fact_reads`]), those grouped under another fact
/// included.
async fn values_served(s: &str, sel: &str, bearer: &str, query: &str) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(o) => {
                if o.contains_key("fact_id") {
                    let value = o.get("value").and_then(Value::as_str).unwrap_or_default();
                    out.push(value.into());
                }
                o.values().for_each(|v| walk(v, out));
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = vec![];
    for v in fact_reads(s, sel, bearer, query).await {
        walk(&v, &mut out);
    }
    out
}

/// `POST /feedback` as `bearer`: the HTTP status and the raw answer.
async fn feedback(
    s: &str,
    sel: &str,
    bearer: &str,
    fact_id: &str,
    signal: &str,
    reason: &str,
) -> (u16, String) {
    post(
        &format!("{s}/feedback{sel}"),
        bearer,
        &json!({"fact_id": fact_id, "signal": signal, "reason": reason}),
    )
    .await
}

/// A memory written straight to the catalog (as ingest would): an episode holding `tag` and a fact whose
/// entity and value carry it. Returns the episode id.
async fn seed(store: &Store, scope: &Scope, tag: &str) -> String {
    store.ensure_scope(scope).await.unwrap();
    let ep = Episode::new("note:owner", format!("{tag} owner note").as_bytes(), &["*"]);
    let id = ep.episode_id.clone();
    let f = Fact::new(&format!("deal:{tag}"), "owner", tag).from_episodes(&[&ep]);
    store.commit(scope, "test", &[ep], &[f]).await.unwrap();
    id
}

/// The tables of `scope`, made as a server from before a delete refused it makes them, of an org or a team that is
/// deleted: with the default org's schemas.
async fn made_by_an_older_server(catalog: &Arc<dyn Catalog>, scope: &Scope) {
    let ns = NamespaceIdent::new(scope.namespace());
    if !catalog.namespace_exists(&ns).await.unwrap() {
        let made = catalog.create_namespace(&ns, HashMap::new()).await;
        made.unwrap();
    }
    let like = NamespaceIdent::new(Scope::Org.namespace());
    for table in catalog.list_tables(&like).await.unwrap() {
        let to = TableIdent::new(ns.clone(), table.name().into());
        if catalog.table_exists(&to).await.unwrap() {
            continue;
        }
        let from = catalog.load_table(&table).await.unwrap();
        let creation = TableCreation::builder()
            .name(table.name().into())
            .schema((**from.metadata().current_schema()).clone())
            .build();
        catalog.create_table(&ns, creation).await.unwrap();
    }
}

/// The table `name` of `scope`, as an older version made and last wrote it: `column`, which that version didn't know,
/// was added since, and nothing written to the table after that.
async fn last_written_without(catalog: &Arc<dyn Catalog>, scope: &Scope, name: &str, column: &str) {
    let ident = TableIdent::new(NamespaceIdent::new(scope.namespace()), name.into());
    let table = catalog.load_table(&ident).await.unwrap();
    let mut m = serde_json::to_value(table.metadata()).unwrap();
    let now = m["schemas"][0].clone();
    assert_eq!(m["schemas"].as_array().unwrap().len(), 1);
    let fields = m["schemas"][0]["fields"].as_array_mut().unwrap();
    fields.retain(|f| f["name"] != column);
    let mut later = now;
    later["schema-id"] = json!(1);
    m["schemas"].as_array_mut().unwrap().push(later);
    m["current-schema-id"] = json!(1);
    let at = format!(
        "{}/metadata/00099-{}.metadata.json",
        table.metadata().location(),
        uuid::Uuid::new_v4()
    );
    std::fs::write(at.trim_start_matches("file://"), m.to_string()).unwrap();
    catalog.drop_table(&ident).await.unwrap();
    catalog.register_table(&ident, at).await.unwrap();
}

/// A fact extracted from episodes already committed (as extraction would): entity and value carry `tag`.
async fn extract(store: &Store, scope: &Scope, tag: &str, from: &[&str]) {
    let mut f = Fact::new(&format!("deal:{tag}"), "owner", tag);
    f.source_episodes = from.iter().map(|s| (*s).into()).collect();
    store.commit(scope, "extractor", &[], &[f]).await.unwrap();
}

/// Bring every scope's fact and passage index up to date, so the index holds what the tables hold.
async fn index(store: &Store, scopes: &[Scope]) {
    for s in scopes {
        memstore::search::update(store, s).await.unwrap();
        memstore::search::passages::update(store, s).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_org_is_exported_a_person_forgotten_and_an_org_deleted_for_good() {
    // Its index location is set in the environment (below), which no other test may see.
    if !crate::own_process(
        "offboarding::an_org_is_exported_a_person_forgotten_and_an_org_deleted_for_good",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&warehouse).unwrap();
    // The index lives under this test's directory, so its files are checked too. Set before any store.
    unsafe { std::env::set_var("AMPUP_MEMORY_INDEX_URI", &index_dir) };
    // The local copies of index vectors a rerank reads (`search::rerank`), here for the server and the CLI alike.
    // Who read a scope's Studio lately is written down every second (`memstore::recent_readers`), and each note without
    // its fact is looked for every second (`memstore::note_facts::backfill`), not every six hours.
    let vectors_dir = dir.path().join("vectors");
    unsafe {
        std::env::set_var(
            "AMPUP_MEMORY_TEST",
            format!(
                "index_rerank_dir={};note_facts_secs=1;maintain_pace_secs=0;\
                 ledger_compact_files=2;home_readers_secs=1",
                vectors_dir.display()
            ),
        )
    };
    // Every audit event is also appended to this file as it is flushed (the SIEM sink).
    let sink_file = dir.path().join("audit-sink.ndjson");
    unsafe {
        std::env::set_var(
            "AMPUP_MEMORY_AUDIT_SINK",
            format!("file:{}", sink_file.display()),
        )
    };
    // The server's maintenance window, held open, compacts the ledger whenever it holds more than two data files,
    // every second: the forget and the delete below race those compactions, as they would a production server's
    // in the night.
    unsafe { std::env::set_var("AMPUP_MEMORY_MAINTAIN_SECS", "1") };
    unsafe { std::env::set_var("AMPUP_MEMORY_MAINTAIN_WINDOW", "always") };
    // Held session rows are committed only where the test flushes them (`sessions::flush`): a later step's
    // conversation is still held as she is forgotten below, and the server's own flush (every minute) would commit it
    // first on a slow run.
    unsafe { std::env::set_var("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600") };
    let roots = [warehouse.as_path(), index_dir.as_path()];
    let in_files =
        |tag: &str| -> Vec<PathBuf> { roots.iter().flat_map(|r| files_with(r, tag)).collect() };
    // The ledger's files that hold `s` (a scope's namespace: every ledger row names its scope).
    // The files that write down who opened a scope's Home lately and name `user`.
    let readers_with = |user: &str| -> Vec<PathBuf> {
        files_with(&warehouse, user)
            .into_iter()
            .filter(|p| p.ends_with("readers/home.json"))
            .collect()
    };
    let ledger_with = |s: &str| -> Vec<PathBuf> {
        files_with(&warehouse, s)
            .into_iter()
            .filter(|p| p.components().any(|c| c.as_os_str() == "ledger"))
            .collect()
    };

    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    // The server reads and writes through a catalog that demotes alice in the middle of a forget, once armed.
    let demote_mid_forget = Arc::new(AtomicBool::new(false));
    let write_late = Arc::new(std::sync::Mutex::new(None));
    let served: Arc<dyn Catalog> = Arc::new(DemoteMidForget {
        aside: Default::default(),
        inner: catalog.clone(),
        store: Store::new(catalog.clone()),
        armed: demote_mid_forget.clone(),
        rewrite: write_late.clone(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        made: Default::default(),
        dropped: Default::default(),
        resends: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    });
    // The operator's admin key, and a plain file key the keys file gives alice's name.
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true},
                      {"id": "alicefile", "sha256": auth::hex(&sha2::Sha256::digest(ALICE_FILE_KEY.as_bytes())),
                       "user": "alice@acme.com"}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let (listener, port) = bound();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(served),
            token_auth: Some(token_auth),
            audit_flush: Some(Duration::from_millis(500)),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::get(s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Two orgs; acme with a team. Alice and Gary are their admins; Bob and Carol plain members.
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com"}, {"user": "carol@acme.com", "teams": ["a1"]}]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
        json!({"op": "invite", "org": "globex", "members": [{"user": "erin@globex.com"}]}),
    ] {
        admin(s, change).await;
    }
    let a_key = format!("msk_{}acmereader", uuid::Uuid::new_v4().simple());
    let b_key = format!("msk_{}globexreader", uuid::Uuid::new_v4().simple());
    admin(
        s,
        json!({"op": "create_key", "org": "acme", "name": "dash", "role": "reader", "key": a_key}),
    )
    .await;
    admin(
        s,
        json!({"op": "create_key", "org": "globex", "name": "dash", "role": "reader", "key": b_key}),
    )
    .await;
    let a_key_sha = auth::hex(&sha2::Sha256::digest(a_key.as_bytes()));
    let [alice, bob, carol, gary, erin] = [
        "alice@acme.com",
        "bob@acme.com",
        "carol@acme.com",
        "gary@globex.com",
        "erin@globex.com",
    ]
    .map(|u| id_token(&issuer, u));

    // Memory. Ingested notes in each scope; notes people wrote over MCP; facts extracted from them.
    let acme = Scope::org("acme").unwrap();
    let a1 = Scope::team("acme", "a1").unwrap();
    let globex = Scope::org("globex").unwrap();
    // A SQL metric over the deals' owners on each: its kept answer is read below before and after the forget.
    for s in [&acme, &a1, &globex] {
        store
            .set_schema(s, "main", "test", &crate::isolation::owners_schema(), false)
            .await
            .unwrap();
    }
    let org_note = seed(&store, &acme, "xqorgalpha").await;
    let team_note = seed(&store, &a1, "xqteamalpha").await;
    let b_note = seed(&store, &globex, "xqorgbeta").await;
    // An acme episode only Bob may read (its ACL names him alone), and a fact from it.
    let secret = Episode::new(
        "note:owner",
        b"xqbobsecret owner note",
        &["user:bob@acme.com"],
    );
    let secret_fact =
        Fact::new("deal:xqbobsecret", "owner", "xqbobsecret").from_episodes(&[&secret]);
    store
        .commit(&acme, "test", &[secret], &[secret_fact])
        .await
        .unwrap();
    // An acme episode shared with the whole org (`group:acme.all`, which its members and keys hold through the
    // directory), and a fact from it.
    let org_wide = Episode::new(
        "note:handbook",
        b"xqorgwide owner note",
        &["group:acme.all"],
    );
    let org_wide_fact =
        Fact::new("deal:xqorgwide", "owner", "xqorgwide").from_episodes(&[&org_wide]);
    store
        .commit(&acme, "test", &[org_wide], &[org_wide_fact])
        .await
        .unwrap();
    // An acme message shared with the whole org, and a fact from it, that its source then deleted: in no export.
    let deleted = Episode::new("slack:C9:1.0", b"xqdeleted owner note", &["group:acme.all"]);
    let deleted_fact = Fact::new("deal:xqdeleted", "owner", "xqdeleted").from_episodes(&[&deleted]);
    store
        .commit(
            &acme,
            "test",
            std::slice::from_ref(&deleted),
            std::slice::from_ref(&deleted_fact),
        )
        .await
        .unwrap();
    store
        .retract_episodes(&acme, "test", &AclTarget::Source("slack:C9:1.0".into()))
        .await
        .unwrap();
    let carol_team = remember(s, "?org=acme&team=a1", &carol, "xqcarolteam owner note").await;
    let carol_org = remember(s, "?org=acme", &carol, "xqcarolorg owner note").await;
    let bob_org = remember(s, "?org=acme", &bob, "xqbobkeeps owner note").await;
    let erin_org = remember(s, "?org=globex", &erin, "xqerinbeta owner note").await;
    extract(&store, &a1, "xqcarolfact", &[&carol_team]).await;
    extract(&store, &acme, "xqbobfact", &[&bob_org]).await;
    // Cites both: once Carol's episode is gone nobody may read it (a fact needs every source), so it goes.
    extract(&store, &acme, "xqmixedfact", &[&carol_org, &bob_org]).await;
    // A team lens's fact in acme (a1's, `Store::commit_lens_extracted`) drawn from Carol's org note: exported with its
    // tag, and her forget takes it like the org's own facts.
    let mut lensed = Fact::new("deal:xqcarollens", "owner", "xqcarollens");
    lensed.source_episodes = [carol_org.as_str().into()].into();
    lensed.tags = lensed
        .tags
        .iter()
        .cloned()
        .chain(["lens-a1".into()])
        .collect();
    let read = memstore::Extraction {
        episode_id: carol_org.clone(),
        extractor: "lens:a1_notes@v1".into(),
        facts: 1,
        tokens: None,
        usd: None,
    };
    store
        .commit_lens_extracted(&acme, "a1_notes@v1", "test", &[lensed], &[read], None)
        .await
        .unwrap();
    index(&store, &[acme.clone(), a1.clone(), globex.clone()]).await;
    let carol_tags = [
        "xqcarolteam",
        "xqcarolorg",
        "xqcarolfact",
        "xqmixedfact",
        "xqcarollens",
    ];
    let acme_tags = [
        "xqorgalpha",
        "xqorgwide",
        "xqteamalpha",
        "xqbobkeeps",
        "xqbobfact",
        "xqbobsecret",
    ];
    let globex_tags = ["xqorgbeta", "xqerinbeta"];
    // The file scan sees what is stored (else every "in no file" below would hold trivially).
    for t in carol_tags.iter().chain(&acme_tags).chain(&globex_tags) {
        assert!(!in_files(t).is_empty(), "{t} should be in the warehouse");
    }
    let acme_ids = [org_note.as_str(), bob_org.as_str(), carol_org.as_str()];
    let a1_ids = [team_note.as_str(), carol_team.as_str()];
    let b_ids = [b_note.as_str(), erin_org.as_str()];
    // The server sees what this test wrote to the tables itself within its staleness window (1 s), not at once,
    // the delete too: until then it serves the deleted message (Bob may read it: it was shared with the whole
    // org), and its export would hold it.
    until(s, "?org=acme", &bob, &acme_ids, "bob reads acme", |r| {
        r.as_ref().is_some_and(|r| {
            [
                "xqorgalpha",
                "xqorgwide",
                "xqbobkeeps",
                "xqcarolorg",
                "xqbobfact",
                "xqmixedfact",
            ]
            .iter()
            .all(|t| r.contains(t))
                && !r.contains("xqdeleted")
        })
    })
    .await;
    until(
        s,
        "?org=acme&team=a1",
        &carol,
        &a1_ids,
        "carol reads a1",
        |r| {
            r.as_ref().is_some_and(|r| {
                ["xqteamalpha", "xqcarolteam", "xqcarolfact"]
                    .iter()
                    .all(|t| r.contains(t))
            })
        },
    )
    .await;
    // Acme's key reads acme (so its use is in the audit and key usage tables).
    until(s, "", &a_key, &acme_ids, "acme's key reads acme", |r| {
        r.as_ref().is_some_and(|r| r.contains("xqorgalpha"))
    })
    .await;

    // Export, by the operator through the CLI: everything of acme's, nothing else, no keys.
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (ok, out, err) = memstore(
        &home,
        &["auth", "login", "--server", s, "--api-key", ADMIN_KEY],
    );
    assert!(ok, "{out}{err}");
    let export = dir.path().join("export");
    let (ok, out, err) = memstore(
        &home,
        &["org", "export", "acme", "--out", export.to_str().unwrap()],
    );
    assert!(ok, "{out}{err}");
    let read = |p: &str| std::fs::read_to_string(export.join(p)).unwrap();
    let (org_facts, org_eps, team_facts, team_eps, entities) = (
        read("org/facts.jsonl"),
        read("org/episodes.jsonl"),
        read("team-a1/facts.jsonl"),
        read("team-a1/episodes.jsonl"),
        read("org/entities.jsonl"),
    );
    for t in ["xqorgalpha", "xqorgwide", "xqbobfact", "xqmixedfact"] {
        assert!(org_facts.contains(t), "{t} in {org_facts}");
    }
    for t in [
        "xqorgalpha",
        "xqorgwide",
        "xqbobkeeps",
        "xqcarolorg",
        "xqbobsecret",
    ] {
        assert!(org_eps.contains(t), "{t} in {org_eps}");
    }
    assert!(org_facts.contains("xqbobsecret"), "{org_facts}");
    assert!(
        org_facts
            .lines()
            .any(|l| l.contains("xqcarollens") && l.contains("lens-a1")),
        "a1's lens fact exported without its tag: {org_facts}"
    );
    assert!(team_facts.contains("xqteamalpha") && team_facts.contains("xqcarolfact"));
    assert!(team_eps.contains("xqteamalpha") && team_eps.contains("xqcarolteam"));
    assert!(entities.contains("deal:xqbobfact"), "{entities}");
    assert!(org_eps.contains(&format!("mcp:remember_memory:{}:notes", "bob@acme.com")));
    let everything: String = [&org_facts, &org_eps, &team_facts, &team_eps, &entities]
        .iter()
        .map(|s| s.as_str())
        .collect();
    for t in globex_tags {
        assert!(!everything.contains(t), "globex's {t} exported with acme");
    }
    assert!(
        !everything.contains("xqdeleted"),
        "a deleted message exported"
    );
    assert!(
        !everything.contains(&a_key_sha) && !everything.contains("msk_"),
        "a key in the export"
    );
    // A message deleted by another writer (another server, a connector's sync) just after an export: the next
    // export, at once, leaves it out, though this server read the org a moment ago.
    let gone = Episode::new("slack:C9:2.0", b"xqjustgone owner note", &["group:acme"]);
    let gone_fact = Fact::new("deal:xqjustgone", "owner", "xqjustgone").from_episodes(&[&gone]);
    store
        .commit(&acme, "test", &[gone], &[gone_fact])
        .await
        .unwrap();
    let again = dir.path().join("export-again");
    let export_again = || {
        let _ = std::fs::remove_dir_all(&again);
        let (ok, out, err) = memstore(
            &home,
            &["org", "export", "acme", "--out", again.to_str().unwrap()],
        );
        assert!(ok, "{out}{err}");
        [
            "org/facts.jsonl",
            "org/episodes.jsonl",
            "org/entities.jsonl",
        ]
        .iter()
        .map(|p| std::fs::read_to_string(again.join(p)).unwrap())
        .collect::<String>()
    };
    let before = export_again();
    assert!(before.contains("xqjustgone"), "{before}");
    store
        .retract_episodes(&acme, "test", &AclTarget::Source("slack:C9:2.0".into()))
        .await
        .unwrap();
    let after = export_again();
    assert!(
        !after.contains("xqjustgone"),
        "a message deleted just before an export exported: {after}"
    );
    // Acme's admin exports what she may read, as every read path gives it to her: the org's scope, with what
    // acme shares with all its members (she holds it as they do, though `/admin` resolves no read), not team a1
    // (she isn't in it: a team is isolated from its org's admins), not the episode only Bob may read nor the
    // fact drawn from it.
    let (status, body) = admin_as(s, &alice, json!({"op": "export_org", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    for t in [
        "xqorgalpha",
        "xqorgwide",
        "xqbobkeeps",
        "xqcarolorg",
        "xqbobfact",
    ] {
        assert!(body.contains(t), "{t} not in acme's admin's export: {body}");
    }
    for t in [
        "xqorgbeta",
        "xqteamalpha",
        "xqcarolteam",
        "xqcarolfact",
        "xqbobsecret",
        "team-a1",
    ] {
        assert!(!body.contains(t), "{t} in acme's admin's export: {body}");
    }

    // Refused: acme's admin exporting globex, a plain member exporting acme, a service key exporting its own
    // org, globex's admin forgetting an acme member (naming acme, or naming no org), a plain member forgetting
    // anyone, acme's admin deleting acme.
    let refusals = [
        (&alice, json!({"op": "export_org", "org": "globex"})),
        (&bob, json!({"op": "export_org", "org": "acme"})),
        (&a_key, json!({"op": "export_org", "org": "acme"})),
        (
            &a_key,
            json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
        ),
        (
            &a_key,
            json!({"op": "delete_org", "org": "acme", "confirm": "acme"}),
        ),
        (
            &ALICE_FILE_KEY.to_string(),
            json!({"op": "export_org", "org": "acme"}),
        ),
        (
            &ALICE_FILE_KEY.to_string(),
            json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
        ),
        (
            &gary,
            json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
        ),
        (
            &gary,
            json!({"op": "forget_user", "user": "carol@acme.com"}),
        ),
        (
            &bob,
            json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
        ),
        (
            &carol,
            json!({"op": "forget_user", "user": "bob@acme.com", "org": "acme"}),
        ),
        (
            &alice,
            json!({"op": "delete_org", "org": "acme", "confirm": "acme"}),
        ),
        (&a_key, json!({"op": "purge_retracted", "org": "acme"})),
        (
            &ALICE_FILE_KEY.to_string(),
            json!({"op": "purge_retracted", "org": "acme"}),
        ),
        (&gary, json!({"op": "purge_retracted", "org": "acme"})),
        (&bob, json!({"op": "purge_retracted", "org": "acme"})),
        // Not its admin either: the operator's alone.
        (&alice, json!({"op": "count_forgotten", "org": "acme"})),
        (&a_key, json!({"op": "count_forgotten", "org": "acme"})),
        (&bob, json!({"op": "count_forgotten", "org": "acme"})),
    ];
    for (who, req) in &refusals {
        let (status, body) = admin_as(s, who, req.clone()).await;
        assert_eq!(status, 403, "{req} should be refused: {body}");
        assert!(!body.contains("xq"), "{body}");
    }
    // An org that doesn't exist is refused the same way as another's: no probing for org names.
    for req in [
        json!({"op": "export_org", "org": "nosuchorg"}),
        json!({"op": "forget_user", "user": "carol@acme.com", "org": "nosuchorg"}),
        json!({"op": "purge_retracted", "org": "nosuchorg"}),
    ] {
        let (status, body) = admin_as(s, &alice, req.clone()).await;
        assert_eq!(status, 403, "{req} should be refused: {body}");
        assert!(
            body.contains("only its admins may") && !body.contains("no org"),
            "{req} tells whether the org exists: {body}"
        );
    }
    // Globex's admin forgetting in globex finds nothing of an acme member's there, and touches no acme memory.
    let (status, body) = admin_as(
        s,
        &gary,
        json!({"op": "forget_user", "user": "carol@acme.com", "org": "globex"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("0 episodes"), "{body}");
    // Acme's admin forgetting globex's admin touches acme only: Gary still runs globex.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "forget_user", "user": "gary@globex.com", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = admin_as(s, &gary, json!({"op": "export_org", "org": "globex"})).await;
    assert!(status == 200 && body.contains("xqorgbeta"), "{body}");
    assert!(
        !body.contains("xqorgwide"),
        "acme's in globex's export: {body}"
    );
    // Nothing was refused into happening.
    until(
        s,
        "?org=acme&team=a1",
        &carol,
        &a1_ids,
        "carol still reads a1",
        |r| r.as_ref().is_some_and(|r| r.contains("xqcarolteam")),
    )
    .await;
    for t in carol_tags {
        assert!(!in_files(t).is_empty(), "{t} gone after refusals");
    }

    // A compaction of acme's episodes before the purge: every file is new, and the passage index carries its rows of
    // the files it replaced to them (written again from no body), in place: its indexes still cover every row, so
    // none is built again. The retracted messages stay hidden from every read.
    index(&store, std::slice::from_ref(&acme)).await;
    // Their segments merged first, as the server's window merges them (it may at any moment): a merge after the
    // segments below are read would be taken for a build.
    while memstore::search::tidy_night(&store, &acme).await.unwrap().0
        + memstore::search::passages::tidy_night(&store, &acme)
            .await
            .unwrap()
            .0
        > 0
    {}
    let segments = memstore::search::passages::index_segments(&store, &acme)
        .await
        .unwrap();
    assert!(!segments.is_empty(), "acme's passages have no index");
    store
        .rewrite_in(
            Some(&acme),
            memstore::EPISODES,
            true,
            None,
            &memstore::offboard::quiet,
        )
        .await
        .unwrap();
    let (written, _, _) = memstore::search::passages::update(&store, &acme)
        .await
        .unwrap();
    assert_eq!(written, 0, "passages written again after a compaction");
    assert_eq!(
        memstore::search::passages::index_segments(&store, &acme)
            .await
            .unwrap(),
        segments,
        "the passage index's indexes were built again after a compaction"
    );
    // And of its facts: the fact index carries its rows of the files it replaced too (written again from no table
    // row) in place: its indexes still cover every row, so none is built again. The facts of the retracted messages
    // stay hidden with them.
    let fact_segments = memstore::search::index_segments(&store, &acme)
        .await
        .unwrap();
    assert!(
        !fact_segments.is_empty(),
        "acme's fact index has no indexes"
    );
    let compacted = store
        .rewrite_in(
            Some(&acme),
            memstore::FACTS,
            true,
            None,
            &memstore::offboard::quiet,
        )
        .await
        .unwrap();
    assert!(compacted.is_some(), "acme's facts weren't rewritten");
    let (written, _) = memstore::search::update(&store, &acme).await.unwrap();
    assert_eq!(written, 0, "facts written again after a compaction");
    assert_eq!(
        memstore::search::index_segments(&store, &acme)
            .await
            .unwrap(),
        fact_segments,
        "the fact index's indexes were built again after a compaction"
    );
    // A fact carry stopped after it moved the rows (marking the new files failed), then another rewrite of the facts
    // before the next update: the rows carried to files no update marked or will write leave the index with the rest,
    // rather than stay there unread for good, and every row is indexed once.
    let fact_dir = PathBuf::from(memstore::search::index_uri(&store, &acme));
    let surplus = || async {
        let mut indexed = 0;
        for part in ["open", "closed"] {
            if let Ok(d) =
                lance::Dataset::open(fact_dir.join(format!("{part}.lance")).to_str().unwrap()).await
            {
                indexed += d.count_rows(None).await.unwrap() as i64;
            }
        }
        let rows = store
            .fact_file_rows(&acme)
            .await
            .unwrap()
            .expect("file counts");
        indexed - rows.values().sum::<u64>() as i64
    };
    seed(&store, &acme, "xqcarryone").await;
    index(&store, std::slice::from_ref(&acme)).await;
    let before = surplus().await;
    let compact_facts = || async {
        store
            .rewrite_in(
                Some(&acme),
                memstore::FACTS,
                true,
                None,
                &memstore::offboard::quiet,
            )
            .await
            .unwrap()
            .expect("acme's facts compacted")
    };
    compact_facts().await;
    let marks = fact_dir.join("files.lance/data");
    let set_mode = |mode: u32| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&marks, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o555);
    let stopped = memstore::search::update(&store, &acme).await;
    set_mode(0o755);
    stopped.expect_err("marking the new files was to fail");
    seed(&store, &acme, "xqcarrytwo").await;
    compact_facts().await;
    memstore::search::update(&store, &acme).await.unwrap();
    assert_eq!(
        surplus().await,
        before,
        "rows carried to files no update marked stayed in the fact index"
    );
    assert!(
        !memstore::search::build_waiting(&store, &acme)
            .await
            .unwrap(),
        "the fact index still has a build to finish"
    );
    until(
        s,
        "?org=acme",
        &bob,
        &[org_note.as_str(), bob_org.as_str()],
        "acme after its episodes were compacted",
        |r| {
            r.as_ref().is_some_and(|r| {
                r.contains("xqbobkeeps") && !r.contains("xqdeleted") && !r.contains("xqjustgone")
            })
        },
    )
    .await;
    assert!(
        !in_files("xqdeleted").is_empty(),
        "a retracted message stays stored until a purge"
    );

    // Acme's admin purges what acme's sources deleted: the messages and their facts leave every file, the
    // rest of acme's memory stays, and running it again finds nothing.
    let (status, body) = admin_as(s, &alice, json!({"op": "purge_retracted", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    let done: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(done["purged"]["episodes"], 2, "{body}");
    assert_eq!(done["purged"]["facts"], 2, "{body}");
    assert_eq!(in_files("xqdeleted"), Vec::<PathBuf>::new());
    assert_eq!(in_files("xqjustgone"), Vec::<PathBuf>::new());
    for t in acme_tags.iter().chain(&carol_tags) {
        assert!(!in_files(t).is_empty(), "{t} went with a purge");
    }
    let (status, body) = admin_as(s, &alice, json!({"op": "purge_retracted", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""episodes":0"#), "{body}");
    // A late retry of the purged message is still retracted.
    store
        .commit(
            &acme,
            "test",
            std::slice::from_ref(&deleted),
            &[deleted_fact],
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    until(
        s,
        "?org=acme",
        &bob,
        &[deleted.episode_id.as_str(), org_note.as_str()],
        "acme after a late retry",
        |r| {
            r.as_ref()
                .is_some_and(|r| !r.contains("xqdeleted") && r.contains("xqorgalpha"))
        },
    )
    .await;

    // Bob and Carol pin the memory they read, as a long-running agent does (`POST /pin`): Bob acme's, Carol a1's.
    // Through his pin Bob reads what he reads unpinned, Carol's note in acme among it. The forget below wins over
    // both pins: a pin never keeps forgotten memory readable, nor stored.
    let take_pin = async |sel: &str, bearer: &str| -> String {
        let (status, body) =
            post(&format!("{s}/pin{sel}"), bearer, &json!({"ttl_secs": 3600})).await;
        assert_eq!(status, 200, "pin {sel}: {body}");
        serde_json::from_str::<Value>(&body).unwrap()["pin"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let bob_pin = take_pin("?org=acme", &bob).await;
    let carol_pin = take_pin("?org=acme&team=a1", &carol).await;
    let bob_pinned = format!("?org=acme&at={bob_pin}");
    until(
        s,
        &bob_pinned,
        &bob,
        &acme_ids,
        "bob through his pin",
        |r| {
            r.as_ref().is_some_and(|r| {
                ["xqorgalpha", "xqbobkeeps", "xqcarolorg", "xqmixedfact"]
                    .iter()
                    .all(|t| r.contains(t))
            })
        },
    )
    .await;

    // Carol's activity (`/admin {op: activity}`) is her org's admins' to read, no one else's, and none of
    // theirs where the org turned it off.
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "log_answer", "arguments": {"question": "xqcarolasked who owns the launch"}}});
    let (_, raw) = post(&format!("{s}/mcp?org=acme"), &carol, &call).await;
    assert!(raw.contains("answer_id"), "{raw}");
    // The entry's id, as the tool's text names it.
    let carol_entry: String = raw
        .split_once("answer_id")
        .map_or("", |(_, r)| r)
        .chars()
        .skip_while(|c| !c.is_ascii_hexdigit())
        .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
        .collect();
    assert!(carol_entry.len() >= 32, "{raw}");
    let conversation = json!({"op": "conversation", "org": "acme", "id": carol_entry});
    let activity = json!({"op": "activity", "org": "acme"});
    let t = Instant::now();
    loop {
        let (status, body) = admin_as(s, &alice, activity.clone()).await;
        assert_eq!(status, 200, "{body}");
        if body.contains("xqcarolasked") && body.contains("carol@acme.com") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "{body}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // A session of hers, once it shows in the activity alice reads and keeps, then ended discarded by her own run:
    // what was kept of the activity is not answered again, the read right after the end doesn't show it.
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "start_session",
        "arguments": {"context": "xqcaroldiscarded summarize the launch notes"}}});
    let (status, raw) = post(&format!("{s}/mcp?org=acme"), &carol, &call).await;
    assert_eq!(status, 200, "{raw}");
    let text: Value = serde_json::from_str(&raw).unwrap();
    let started: Value = serde_json::from_str(
        text["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("{}"),
    )
    .unwrap_or_default();
    let discarded = started["session_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!discarded.is_empty(), "{raw}");
    memstore::sessions::flush().await.unwrap();
    let t = Instant::now();
    loop {
        let (status, body) = admin_as(s, &alice, activity.clone()).await;
        assert_eq!(status, 200, "{body}");
        if body.contains("xqcaroldiscarded") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "{body}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "end_session",
        "arguments": {"session_id": discarded, "task": "summarize the launch notes", "discard": true,
                      "transcript": "User: summarize the launch notes\nClaude: summarized"}}});
    let (status, raw) = post(&format!("{s}/mcp?org=acme"), &carol, &call).await;
    assert_eq!(status, 200, "{raw}");
    memstore::sessions::flush().await.unwrap();
    let (status, body) = admin_as(s, &alice, activity.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        !body.contains("xqcaroldiscarded"),
        "her discarded session read right after its end: {body}"
    );
    // A branch's conflicts show their admin each side's values, but only those they may read: a value from Bob's
    // private note is withheld (counted, never shown). A member may not resolve them by merging.
    {
        let ep = |src: &str, body: &str, acl: &[&str]| Episode::new(src, body.as_bytes(), acl);
        let shared = ep("note:owner", "xqres shared note", &["group:acme.all"]);
        let private = ep("note:owner", "xqres bob only note", &["user:bob@acme.com"]);
        store
            .commit(&acme, "test", &[shared.clone(), private.clone()], &[])
            .await
            .unwrap();
        store
            .create_branch(&acme, "resolve", "tester")
            .await
            .unwrap();
        let f =
            |p: &str, v: &str, from: &Episode| Fact::new("deal:xqres", p, v).from_episodes(&[from]);
        store
            .commit(
                &acme,
                "test",
                &[],
                &[
                    f("owner", "xqmainowner", &shared),
                    f("secret", "xqmainsecret", &private),
                ],
            )
            .await
            .unwrap();
        store
            .commit_on(
                &acme,
                "resolve",
                "agent",
                &[],
                &[
                    f("owner", "xqbranchowner", &shared),
                    f("secret", "xqbranchsecret", &private),
                ],
            )
            .await
            .unwrap();
        let diff = json!({"op": "branch_diff", "org": "acme", "branch": "resolve"});
        let t = Instant::now();
        // The server reads the ledger as cached: the branch shows up within its refresh.
        let body = loop {
            let (status, body) = admin_as(s, &alice, diff.clone()).await;
            if status == 200 && body.contains("xqbranchowner") && body.contains("xqmainowner") {
                break body;
            }
            assert!(t.elapsed() < Duration::from_secs(30), "{body}");
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        assert!(body.contains("deal:xqres.secret"), "{body}");
        assert!(
            !body.contains("xqmainsecret") && !body.contains("xqbranchsecret"),
            "{body}"
        );
        let keep = json!({"op": "merge_branch", "org": "acme", "branch": "resolve",
            "keep": {"deal:xqres.owner": "main", "deal:xqres.secret": "branch"}});
        for who in [&bob, &gary] {
            let (status, body) = admin_as(s, who, keep.clone()).await;
            assert_eq!(status, 403, "{body}");
            assert!(
                !body.contains("xqmainsecret") && !body.contains("xqbranchsecret"),
                "{body}"
            );
        }
    }
    // Her admin reads the entry whole, and so does she: it is hers (the advice page links each of her sessions).
    for who in [&alice, &carol] {
        let (status, body) = admin_as(s, who, conversation.clone()).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("xqcarolasked"), "{body}");
    }
    // And the facts from what she wrote (Studio's "by person" filter): those citing her note, no one else's.
    let user_facts = json!({"op": "user_facts", "org": "acme", "user": "Carol@acme.com"});
    let (status, body) = admin_as(s, &alice, user_facts.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("xqmixedfact"), "{body}");
    assert!(
        !body.contains("xqbobfact") && !body.contains("xqorgalpha"),
        "{body}"
    );
    for (who, req) in [
        (&bob, activity.clone()),
        (&bob, conversation.clone()),
        (&gary, conversation.clone()),
        (&ALICE_FILE_KEY.to_string(), conversation.clone()),
        (
            &alice,
            json!({"op": "conversation", "org": "acme", "team": "a1", "id": carol_entry}),
        ),
        (&gary, activity.clone()),
        (&ALICE_FILE_KEY.to_string(), activity.clone()),
        (&bob, user_facts.clone()),
        (&gary, user_facts.clone()),
        (&ALICE_FILE_KEY.to_string(), user_facts.clone()),
        (
            &alice,
            json!({"op": "user_facts", "org": "acme", "team": "a1", "user": "carol@acme.com"}),
        ),
        (&bob, json!({"op": "advice_trail", "org": "acme"})),
        (&gary, json!({"op": "advice_trail", "org": "acme"})),
        // Where the team's learning stands: the org's admins only, never a key.
        (&bob, json!({"op": "advice_status", "org": "acme"})),
        (&gary, json!({"op": "advice_status", "org": "acme"})),
        (
            &ALICE_FILE_KEY.to_string(),
            json!({"op": "advice_status", "org": "acme"}),
        ),
        // Ratifying a note serves it to everyone: the org's admins only, never a key.
        (
            &bob,
            json!({"op": "ratify_advice", "org": "acme", "keys": ["work/do-it"]}),
        ),
        (
            &gary,
            json!({"op": "ratify_advice", "org": "acme", "keys": ["work/do-it"]}),
        ),
        (
            &ALICE_FILE_KEY.to_string(),
            json!({"op": "ratify_advice", "org": "acme", "keys": ["work/do-it"]}),
        ),
        // A team is isolated from the rest of its org, its admins included: Alice isn't in a1.
        (
            &alice,
            json!({"op": "activity", "org": "acme", "team": "a1"}),
        ),
        (
            &alice,
            json!({"op": "advice_trail", "org": "acme", "team": "a1"}),
        ),
        (
            &alice,
            json!({"op": "advice_status", "org": "acme", "team": "a1"}),
        ),
        // A branch's diff and its merge into main: the org's admins, a team's only for its readers.
        (
            &bob,
            json!({"op": "branch_diff", "org": "acme", "branch": "trial"}),
        ),
        (
            &bob,
            json!({"op": "merge_branch", "org": "acme", "branch": "trial"}),
        ),
        (
            &gary,
            json!({"op": "merge_branch", "org": "acme", "branch": "trial"}),
        ),
        (
            &alice,
            json!({"op": "branch_diff", "org": "acme", "team": "a1", "branch": "trial"}),
        ),
        (
            &alice,
            json!({"op": "merge_branch", "org": "acme", "team": "a1", "branch": "trial"}),
        ),
    ] {
        let (status, body) = admin_as(s, who, req.clone()).await;
        assert_eq!(status, 403, "{req}: {body}");
        assert!(
            !body.contains("xqcarolasked") && !body.contains("xqmixedfact"),
            "{body}"
        );
    }
    // The org's admin reads it: counts and note keys, no one's runs.
    let (status, body) = admin_as(s, &alice, json!({"op": "advice_status", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        !body.contains("xqcarolasked") && !body.contains("xqmixedfact"),
        "{body}"
    );
    // The setting is the org's: a team's is refused, never taken and ignored.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "set_settings", "org": "acme", "team": "a1", "settings": {"activity": false}}),
    )
    .await;
    assert_ne!(status, 200, "{body}");
    let off = json!({"op": "set_settings", "org": "acme", "settings": {"activity": false}});
    let (status, body) = admin_as(s, &alice, off).await;
    assert_eq!(status, 200, "{body}");
    for req in [
        activity.clone(),
        conversation.clone(),
        user_facts.clone(),
        json!({"op": "advice_trail", "org": "acme"}),
    ] {
        let (status, body) = admin_as(s, &alice, req.clone()).await;
        assert_eq!(status, 403, "{req}: {body}");
        assert!(
            !body.contains("xqcarolasked") && !body.contains("xqmixedfact"),
            "{body}"
        );
    }
    // Her own session stays hers to read with the setting off.
    let (status, body) = admin_as(s, &carol, conversation.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("xqcarolasked"), "{body}");
    let on = json!({"op": "set_settings", "org": "acme", "settings": {"activity": true}});
    let (status, body) = admin_as(s, &alice, on).await;
    assert_eq!(status, 200, "{body}");

    // Carol is in a session as she is forgotten: its row is held for the next flush (`memstore::sessions`), not
    // committed yet. Acme gives each session a branch of its own: what she remembers in it is on that branch,
    // not yet merged, as she is forgotten.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "set_settings", "org": "acme", "settings": {"session_branches": true}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "start_session", "arguments": {"harness": "claude-code", "context": "xqcarolsession plan the launch"}}});
    let (_, raw) = post(&format!("{s}/mcp?org=acme"), &carol, &call).await;
    assert!(raw.contains("session_id"), "{raw}");
    let text: Value = serde_json::from_str(&raw).unwrap();
    let started: Value = serde_json::from_str(
        text["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("{}"),
    )
    .unwrap_or_default();
    let sid = started["session_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!sid.is_empty(), "{raw}");
    // A step of it keeps her conversation so far as her session's own record (`memstore:session:<id>:conversation`),
    // which the forget takes too.
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "get_advice", "arguments": {"session_id": sid, "question": "wrap up the launch plan",
            "moment": "done", "conversation_so_far": "User: xqcarolconvo the launch plan goes to legal first"}}});
    let (status, raw) = post(&format!("{s}/mcp?org=acme"), &carol, &call).await;
    assert_eq!(status, 200, "{raw}");
    // The step holds it for the next flush, as an end holds its transcript; flushed, it is on main for the forget to
    // take.
    memstore::sessions::flush().await.unwrap();
    assert!(
        !in_files("xqcarolconvo").is_empty(),
        "her conversation so far wasn't kept: {raw}"
    );
    // The hook's Stops send it in parts, each from where the last answer said main has it. She forgets one: sent
    // again with more after it, only what is after it is kept, and cut so that it can't be told apart, none is.
    let ask = |path: &str, name: &str, args: Value| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        let (who, url) = (carol.clone(), format!("{s}{path}?org=acme"));
        async move {
            let (status, raw) = post(&url, &who, &call).await;
            assert_eq!(status, 200, "{raw}");
            let v: Value = serde_json::from_str(&raw).unwrap();
            let text = &v["result"]["content"][0]["text"];
            text.as_str().unwrap_or_default().to_string()
        }
    };
    let stop = |to: u64, said: &str| {
        let sent = ask(
            "/mcp/hook",
            "get_advice",
            json!({"session_id": sid, "question": "-", "event": {"kind": "stop"}, "keep": false,
                   "conversation_from": 0, "conversation_to": to, "conversation_so_far": said}),
        );
        async move {
            let said = sent.await;
            let v: Value = serde_json::from_str(&said).unwrap_or_else(|e| panic!("{e}: {said}"));
            memstore::sessions::flush().await.unwrap();
            v["kept_to"].as_u64()
        }
    };
    // What she reads of a part once her reads show it: they may be a moment behind a commit.
    let kept_part = |from: u64, to: u64, has: &'static str| {
        let ask = &ask;
        let doc = json!({"document": format!("sessions/{sid}/conversation/{from:010}-{to:010}")});
        async move {
            let mut read = String::new();
            for _ in 0..100 {
                read = ask("/mcp", "get_episode", doc.clone()).await;
                if read.contains(has) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            assert!(read.contains(has), "{from} to {to}: {read}");
            read
        }
    };
    // Every part committed, those taken away too (read with a fresh store, no cache).
    let committed = || async {
        let main = Store::new(catalog.clone())
            .pin(&acme, memstore::MAIN)
            .await
            .unwrap();
        let prefix = format!("sessions/{sid}/conversation/");
        let parts = main.vis().document_versions(&prefix);
        let parts = parts
            .into_iter()
            .map(|(k, _)| k[prefix.len()..].to_string());
        parts.collect::<Vec<_>>()
    };
    let first = "User: xqcarolpartgone ship it\nClaude: shipped";
    assert_eq!(
        stop(2, first).await,
        Some(0),
        "said to be kept while it was only held"
    );
    kept_part(0, 2, "xqcarolpartgone").await;
    let id = Store::new(catalog.clone())
        .pin(&acme, memstore::MAIN)
        .await
        .unwrap()
        .vis()
        .document_versions(&format!("sessions/{sid}/conversation/"))[0]
        .1[0]
        .to_string();
    let said = ask("/mcp", "forget_memory", json!({"episode_id": id})).await;
    assert!(said.contains("forgot episode"), "{said}");
    let more = format!("{first}\nUser: xqcarolpartafter now the notes");
    assert_eq!(stop(4, &more).await, Some(2));
    let after = kept_part(2, 4, "xqcarolpartafter").await;
    assert!(!after.contains("xqcarolpartgone"), "{after}");
    let cut = "User: xqcarolpartgone ship\n[… 90 characters left out …]\nClaude: noted";
    assert_eq!(stop(6, cut).await, Some(4));
    assert_eq!(
        committed().await,
        ["0000000000-0000000002", "0000000002-0000000004"],
        "a part holding one she forgot was kept"
    );
    let gone = json!({"document": format!("sessions/{sid}/conversation/0000000000-0000000002")});
    let read = ask("/mcp", "get_episode", gone).await;
    assert!(
        !read.contains("xqcarolpartgone"),
        "a part of her conversation she forgot is read again: {read}"
    );
    // An admin deletes what another session of hers said, and its transcript, by source: neither what was committed
    // nor what was still held comes back when a hook sends it again, however it cuts it, and what is new is kept.
    let started = ask(
        "/mcp",
        "start_session",
        json!({"context": "the next launch"}),
    )
    .await;
    let started: Value = serde_json::from_str(&started).unwrap();
    let other = started["session_id"].as_str().unwrap().to_string();
    let send = |from: u64, to: u64, said: &str| {
        let event = json!({"session_id": other, "question": "-", "event": {"kind": "stop"}, "keep": false,
                           "conversation_from": from, "conversation_to": to, "conversation_so_far": said});
        ask("/mcp/hook", "get_advice", event)
    };
    let sent = |from: u64, to: u64, said: &str| {
        let body = json!({"harness": "claude-code", "repo": "launch", "session_id": "s-xqdeleted",
                          "from": from, "to": to, "text": format!("Its transcript.\n\n{said}")});
        let (who, url) = (carol.clone(), format!("{s}/transcripts?org=acme"));
        async move { post(&url, &who, &body).await.1 }
    };
    let delete = |rest: String| {
        let body = json!({"source": format!("mcp:remember_memory:carol@acme.com:memstore:{rest}")});
        let (who, url) = (alice.clone(), format!("{s}/retract?org=acme"));
        async move {
            let (status, said) = post(&url, &who, &body).await;
            assert_eq!(status, 200, "{said}");
            serde_json::from_str::<Value>(&said).unwrap()["retracted"].clone()
        }
    };
    let one = "User: xqcarolsrcone";
    let two = "User: xqcarolsrctwo";
    let three = "User: xqcarolsrcthree";
    send(0, 2, one).await;
    memstore::sessions::flush().await.unwrap();
    send(2, 4, two).await;
    let gone = delete(format!("session:{other}:conversation")).await;
    assert_eq!(gone, json!(2), "what was held isn't deleted");
    send(2, 4, two).await;
    send(0, 6, &format!("{one}\n{two}\n{three}")).await;
    memstore::sessions::flush().await.unwrap();
    let body = sent(0, 4, "User: xqcarolsrcran").await;
    assert!(body.contains(r#""kept":true"#), "{body}");
    let gone = delete("transcript:claude-code:launch:s-xqdeleted".into()).await;
    assert_eq!(gone, json!(1));
    for (from, to) in [(0, 4), (0, 9), (2, 9)] {
        let body = sent(from, to, "User: xqcarolsrcran\n\nUser: more").await;
        assert!(
            body.contains(r#""forgotten":true"#),
            "{from} to {to}: {body}"
        );
    }
    let body = sent(4, 9, "User: xqcarolsrcnext").await;
    assert!(body.contains(r#""kept":true"#), "{body}");
    let fresh = Store::new(catalog.clone());
    let main = fresh.pin(&acme, memstore::MAIN).await.unwrap();
    let mut said = String::new();
    for prefix in [
        format!("sessions/{other}/conversation/"),
        "transcripts/claude-code/s-xqdeleted/".to_string(),
    ] {
        for (_, ids) in main.vis().document_versions(&prefix) {
            for id in ids.into_iter().filter(|id| !main.vis().is_gone(id)) {
                let body = fresh.episode_bodies(&acme, vec![id.into()]).await.unwrap();
                said += &String::from_utf8_lossy(&body[id]);
            }
        }
    }
    assert!(
        said.contains("xqcarolsrcthree") && said.contains("xqcarolsrcnext"),
        "{said}"
    );
    assert!(
        ["xqcarolsrcone", "xqcarolsrctwo", "xqcarolsrcran"]
            .iter()
            .all(|t| !said.contains(t)),
        "what was deleted by its source is current again: {said}"
    );
    // A later step's whole conversation isn't kept, as she forgot a part of it: the step says so, and no flush
    // writes it.
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "get_advice", "arguments": {"session_id": sid, "question": "wrap up the launch plan",
            "moment": "done", "conversation_so_far": "User: xqcarolheldconvo legal signed off"}}});
    let (status, raw) = post(&format!("{s}/mcp?org=acme"), &carol, &call).await;
    assert_eq!(status, 200, "{raw}");
    assert!(raw.contains("was not kept"), "{raw}");
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "remember_memory", "arguments": {"source": "notes", "body": "xqcarolbranch owner note",
            "for": "team", "session_id": sid}}});
    let (_, raw) = post(&format!("{s}/mcp?org=acme"), &carol, &call).await;
    assert!(raw.contains("session's branch s-"), "{raw}");
    let branch_note = raw
        .split("episode ")
        .nth(1)
        .and_then(|t| t.split(',').next())
        .unwrap()
        .to_string();
    let branch: String = raw
        .split("branch s-")
        .nth(1)
        .map(|t| {
            format!(
                "s-{}",
                t.chars()
                    .take_while(|c| c.is_ascii_hexdigit())
                    .collect::<String>()
            )
        })
        .unwrap();
    let on_branch = format!("?org=acme&branch={branch}");
    until(
        s,
        &on_branch,
        &alice,
        &[&branch_note],
        "carol's note on her session's branch",
        |r| r.as_ref().is_some_and(|r| r.contains("xqcarolbranch")),
    )
    .await;
    // Main doesn't have it until the session's branch merges.
    let main = reads(s, "?org=acme", &alice, &[&branch_note])
        .await
        .unwrap();
    assert!(!main.contains("xqcarolbranch"), "{main}");
    // Owner review ahead of the forget. Alice makes Bob the owner of `deal:xqgov` and Bob transfers it to Carol;
    // Bob drafts a change to it on a branch whose evidence is a note Carol wrote, and proposes it; Carol rejects
    // it with a note. The proposal's row quotes the proposed value, the decision's row her note: the forget takes
    // her ownership, her decision and the proposal (its evidence is hers) out of every file, and the entity
    // publishes freely again. Bob doesn't own it again: the forget takes the entity's whole ownership history,
    // not her row alone (with hers alone gone, his would be the latest row once more).
    let gov_note = remember(s, "?org=acme", &carol, "xqgovsource owner note").await;
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "set_entity_owner", "org": "acme", "entity": "deal:xqgov", "owner": "bob@acme.com"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let owned: Value = serde_json::from_str(&body).unwrap();
    let (status, body) = admin_as(
        s,
        &bob,
        json!({"op": "set_entity_owner", "org": "acme", "entity": "deal:xqgov", "owner": "carol@acme.com",
               "revision": owned["result"]["revision"]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("carol@acme.com"), "{body}");
    store
        .create_branch(&acme, "govreview", "agent")
        .await
        .unwrap();
    let mut gov_fact = Fact::new("deal:xqgov", "owner", "xqgovvalue");
    gov_fact.source_episodes = [gov_note.as_str().into()].into();
    store
        .commit_on(&acme, "govreview", "agent", &[], &[gov_fact])
        .await
        .unwrap();
    let (status, body) = admin_as(
        s,
        &bob,
        json!({"op": "propose_branch", "org": "acme", "branch": "govreview"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let proposed: Value = serde_json::from_str(&body).unwrap();
    let gov_proposal = proposed["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, body) = admin_as(
        s,
        &carol,
        json!({"op": "review_proposal", "org": "acme", "proposal": gov_proposal, "decision": "reject",
               "digest": proposed["result"]["proposal"]["digest"], "note": "xqgovnote: not our policy"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""status":"rejected""#), "{body}");
    for t in ["xqgovsource", "xqgovvalue", "xqgovnote"] {
        assert!(!in_files(t).is_empty(), "{t} is stored before the forget");
    }
    // Advice traces ahead of the forget. Off until the operator turns them on (an org admin may not): Carol's hook
    // is told so and nothing is kept. On, her session's transcript is kept, tool results and all but an advisor's
    // encrypted reply; acme's admin exports it as one example per call, and neither a plain member nor another
    // org's admin may. The forget below takes it out of every file.
    let trace = json!({"session_id": "s-xqtrace", "file": "s-xqtrace", "lines": [
        {"type": "user", "uuid": "u1", "parentUuid": null, "message": {"role": "user", "content": "fix the launch"}},
        {"type": "assistant", "uuid": "a1", "parentUuid": "u1", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cat plan"}},
            {"type": "tool_use", "id": "t2", "name": "mcp__ampup-memory__get_episode", "input": {}}]}},
        {"type": "user", "uuid": "u2", "parentUuid": "a1", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t0", "content": format!("episode {}: xqcarolread in a call sent before", "a1".repeat(32))},
            {"type": "tool_result", "tool_use_id": "t2", "content": "xqcarolread the launch notes"},
            {"type": "tool_result", "tool_use_id": "t1", "content": "xqcarolprefix launch plan"}]}},
        {"type": "assistant", "uuid": "a2", "parentUuid": "u2", "message": {"role": "assistant", "content": [
            {"type": "server_tool_use", "id": "v1", "name": "advisor", "input": {}}]}},
        {"type": "assistant", "uuid": "a3", "parentUuid": "a2", "message": {"role": "assistant", "content": [
            {"type": "advisor_tool_result", "tool_use_id": "v1", "content":
                {"type": "advisor_redacted_result", "encrypted_content": "xqencryptedadvice"}}]}},
        {"type": "assistant", "uuid": "a4", "parentUuid": "a3", "message": {"role": "assistant", "content": [
            {"type": "text", "text": "xqcarolnextturn on it"}]}}],
        "calls": [{"kind": "advisor", "call_id": "v1", "line_uuid": "a2", "result_uuid": "a3", "status": "encrypted"}]});
    let (status, body) = post(&format!("{s}/advice-traces?org=acme"), &carol, &trace).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""off":true"#), "{body}");
    assert!(in_files("xqcarolprefix").is_empty());
    let traces_on =
        json!({"op": "set_settings", "org": "acme", "settings": {"advice_traces": true}});
    let (status, body) = admin_as(s, &alice, traces_on.clone()).await;
    assert_eq!(
        status, 403,
        "an org admin may not turn advice traces on: {body}"
    );
    admin(s, traces_on).await;
    let (status, body) = post(&format!("{s}/advice-traces?org=acme"), &carol, &trace).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""kept":true"#), "{body}");
    assert!(!in_files("xqcarolprefix").is_empty());
    assert!(
        in_files("xqencryptedadvice").is_empty(),
        "an encrypted reply is never kept"
    );
    assert!(
        in_files("xqcarolread").is_empty(),
        "what memory answered in a traced session is kept with it"
    );
    // As the session goes on, the next part carries only what it gained (the first came as a client from before
    // sends a transcript, whole); a part sent again is kept once; the export merges a session's parts, so the second
    // ask's conversation reaches back into the first part.
    let (status, body) = post(&format!("{s}/advice-traces?org=acme"), &carol, &trace).await;
    assert_eq!(status, 200, "{body}");
    let more = json!({"session_id": "s-xqtrace", "files": [{"file": "s-xqtrace", "lines": [
        {"type": "user", "uuid": "u5", "parentUuid": "a4", "message": {"role": "user", "content": "now ship it"}},
        {"type": "assistant", "uuid": "a5", "parentUuid": "u5", "message": {"role": "assistant", "content": [
            {"type": "server_tool_use", "id": "v2", "name": "advisor", "input": {}}]}},
        {"type": "assistant", "uuid": "a6", "parentUuid": "a5", "message": {"role": "assistant", "content": [
            {"type": "text", "text": "shipping"}]}}],
        "calls": [{"kind": "advisor", "call_id": "v2", "line_uuid": "a5", "result_uuid": "a5", "status": "encrypted"}]}]});
    let (status, body) = post(&format!("{s}/advice-traces?org=acme"), &carol, &more).await;
    assert_eq!(status, 200, "{body}");
    // Bob sends a trace under her session's id: it is his own, and neither joins nor hides hers.
    let bobs: Value =
        serde_json::from_str(&trace.to_string().replace("xqcarol", "xqbobtrace")).unwrap();
    let (status, body) = post(&format!("{s}/advice-traces?org=acme"), &bob, &bobs).await;
    assert_eq!(status, 200, "{body}");
    let export = json!({"op": "advice_traces", "org": "acme"});
    let (status, body) = admin_as(s, &alice, export.clone()).await;
    assert_eq!(status, 200, "{body}");
    let ex: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(ex["examples"].as_array().map(Vec::len), Some(3), "{body}");
    let by = |who: &str, call: &str| {
        ex["examples"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["author"] == who && e["call_id"] == call)
            .cloned()
    };
    assert!(by("bob@acme.com", "v1").is_some(), "{body}");
    let first = by("carol@acme.com", "v1").expect("Bob's trace hid Carol's");
    assert_eq!(first["prefix"].as_array().map(Vec::len), Some(4), "{body}");
    let second = by("carol@acme.com", "v2").expect("her second part");
    assert_eq!(second["prefix"].as_array().map(Vec::len), Some(8), "{body}");
    assert!(
        body.contains("xqcarolprefix") && body.contains("xqcarolnextturn"),
        "{body}"
    );
    for (who, what) in [(&bob, "a plain member"), (&gary, "another org's admin")] {
        let (status, body) = admin_as(s, who, export.clone()).await;
        assert_eq!(status, 403, "{what} reads acme's advice traces: {body}");
        assert!(!body.contains("xqcarolprefix"), "{body}");
    }
    // Session transcripts ahead of the forget. Kept unless the org turns them off; acme's admins turn them off:
    // Carol's hook is told so and nothing is kept, and so is the hook of acme's reader key, which may keep none,
    // rather than refused at every turn; on again, the key is refused. On, each part of her session's transcript is
    // her own episode: she reads it, by its id or its document, and neither Bob nor acme's admin does through the
    // memory's reads (its admins read it through `/admin` alone); a part sent again is no new version. The forget
    // below takes every part out of every file.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "set_settings", "org": "acme", "settings": {"transcripts": false}}),
    )
    .await;
    assert_eq!(status, 200, "an org admin turns transcripts off: {body}");
    let part = |from: u64, said: &str| {
        json!({"harness": "claude-code", "repo": "launch", "session_id": "s-xqscript", "from": from,
               "text": format!("Claude Code session s-xqscript in launch: its transcript from entry {from}.\n\n\
                                Claude called Bash (call 1):\n  {{\"command\":\"cat plan\"}}\n\n\
                                Result of Bash (call 1):\n  {said} launch plan\n  \n  second line")})
    };
    let (status, body) = post(
        &format!("{s}/transcripts?org=acme"),
        &carol,
        &part(0, "xqcarolran"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""off":true"#), "{body}");
    assert!(in_files("xqcarolran").is_empty());
    let key_check = json!({"check": true, "harness": "claude-code", "session_id": "s-xqkey"});
    let (status, body) = post(&format!("{s}/transcripts"), &a_key, &key_check).await;
    assert_eq!(
        status, 200,
        "a key is refused where transcripts are off: {body}"
    );
    assert!(body.contains(r#""off":true"#), "{body}");
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "set_settings", "org": "acme", "settings": {"transcripts": true}}),
    )
    .await;
    assert_eq!(
        status, 200,
        "an org admin turns transcripts on again: {body}"
    );
    let (status, body) = post(&format!("{s}/transcripts"), &a_key, &key_check).await;
    assert_eq!(status, 403, "a reader key keeps transcripts: {body}");
    let mut parts = vec![];
    for (from, said) in [(0, "xqcarolran"), (0, "xqcarolran"), (3, "xqcarolsaw")] {
        let (status, body) = post(
            &format!("{s}/transcripts?org=acme"),
            &carol,
            &part(from, said),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["kept"], true, "{body}");
        parts.push(v["episode_id"].as_str().unwrap().to_string());
    }
    assert_eq!(parts[0], parts[1], "a part sent again was kept twice");
    assert!(!in_files("xqcarolran").is_empty() && !in_files("xqcarolsaw").is_empty());
    let episode = |who: &str, args: Value| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "get_episode", "arguments": args}});
        let who = who.to_string();
        async move { post(&format!("{s}/mcp?org=acme"), &who, &call).await.1 }
    };
    let listing = json!({"document": "transcripts/claude-code/s-xqscript/"});
    let body = episode(&carol, listing.clone()).await;
    assert!(
        body.contains("s-xqscript/00000000") && body.contains("s-xqscript/00000003"),
        "{body}"
    );
    let body = episode(&carol, json!({"episode_id": parts[2]})).await;
    assert!(body.contains("xqcarolsaw"), "{body}");
    for (who, what) in [(&bob, "a plain member"), (&alice, "acme's admin")] {
        let body = episode(who, json!({"episode_id": parts[0]})).await;
        assert!(
            !body.contains("xqcarolran"),
            "{what} read her transcript: {body}"
        );
        let body = episode(who, listing.clone()).await;
        assert!(
            !body.contains("s-xqscript/0"),
            "{what} listed her transcript: {body}"
        );
        let body = episode(
            who,
            json!({"document": "transcripts/claude-code/s-xqscript/00000000"}),
        )
        .await;
        assert!(
            !body.contains("xqcarolran"),
            "{what} read her transcript: {body}"
        );
    }
    // Sent again with more, a part is a new version of it. Carol forgets the newest, and every version goes: neither
    // is read by its id or its document, listed or matched, exported by the operator, and sending it again keeps
    // nothing, from the same entry or from a hook that lost its marker.
    let more = part(3, "xqcarolsaw xqcarolmore");
    let (status, body) = post(&format!("{s}/transcripts?org=acme"), &carol, &more).await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let newest = v["episode_id"].as_str().unwrap().to_string();
    assert_ne!(
        newest, parts[2],
        "sent with more, the part is a new version: {body}"
    );
    let part3 = json!({"document": "transcripts/claude-code/s-xqscript/00000003"});
    assert!(episode(&carol, part3.clone()).await.contains("xqcarolmore"));
    // Her turns are in the index of her sessions, which finds them.
    let turn_files = |tag: &str| files_with(&index_dir, tag);
    let sync_turns = async || {
        store.fresh_visibility(&acme, "main").await.unwrap();
        memstore::turns::sync_now(&store, &acme).await.unwrap();
    };
    let turns = |query: &str| {
        let (who, req) = (
            carol.clone(),
            json!({"query": query, "session_id": "s-xqscript"}),
        );
        async move {
            let (status, body) = post(&format!("{s}/turns/search?org=acme"), &who, &req).await;
            assert_eq!(status, 200, "{body}");
            body
        }
    };
    sync_turns().await;
    for t in ["xqcarolran", "xqcarolsaw", "xqcarolmore"] {
        assert!(!turn_files(t).is_empty(), "{t} is not in her turns' index");
        assert!(turns(t).await.contains(t), "{t} is not found in her turns");
    }
    let tool = |name: &str, args: Value| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        let who = carol.clone();
        async move { post(&format!("{s}/mcp?org=acme"), &who, &call).await.1 }
    };
    // A later session of hers searches memory and her turns, through a hook client that sends the start of any tool's
    // answer in the session's trace: while it runs (its middle cut, the rest of an answer after the cut) and as it
    // ends. No file keeps the words found, so forgetting the turn leaves none; the rest of the trace is kept.
    let quoting = |kept: &str| {
        format!(
            "User: find the launch plan {kept}\n  tool mcp__ampup-memory__search_memory {{\"query\":\"launch\"}}\n    -> \
             1. xqcarolquoted owns the launch…\n  tool mcp__ampup-memory__search_sessions {{\"query\":\"launch\"}}\n    \
             -> [1200 tok] session s-xqscript turn 3 · user · [1b4d p1] xqcarolquoted launch…\nClaude: found it\n\
             [… 900 characters left out …]\nxqcarolquoted launch plan of a past turn…\nClaude: {kept} went on"
        )
    };
    let hook = |name: &str, args: Value| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        let who = carol.clone();
        async move {
            let (status, body) = post(&format!("{s}/mcp/hook?org=acme"), &who, &call).await;
            assert!(
                status == 200 && !body.contains(r#""isError":true"#),
                "{status} {body}"
            );
            body
        }
    };
    let opened = hook("start_session", json!({"question": "find the launch plan"})).await;
    let v: Value = serde_json::from_str(&opened).unwrap();
    let text = v["result"]["content"][0]["text"].as_str().unwrap();
    let v: Value = serde_json::from_str(text).unwrap();
    let sid = v["session_id"].as_str().unwrap().to_string();
    let stop = json!({"session_id": sid, "question": "-", "event": {"kind": "stop"},
                      "conversation_so_far": quoting("xqcarolstopped"), "conversation_from": 0, "conversation_to": 9});
    hook("get_advice", stop).await;
    let end = json!({"session_id": sid, "transcript": quoting("xqcarolended"), "outcome": "found"});
    hook("end_session", end).await;
    memstore::sessions::flush().await.unwrap();
    for t in ["xqcarolstopped", "xqcarolended"] {
        assert!(!files_with(dir.path(), t).is_empty(), "{t} is not kept");
    }
    assert_eq!(
        files_with(dir.path(), "xqcarolheldconvo"),
        Vec::<PathBuf>::new(),
        "a whole conversation is kept after a part of it was forgotten"
    );
    assert_eq!(
        files_with(dir.path(), "xqcarolquoted"),
        Vec::<PathBuf>::new(),
        "a session that searched memory keeps what it found"
    );
    // The session's OpenTelemetry exports are the same words kept a second way: the org's ingest key sends them, to
    // the readers it names, and each span says whose session it is (`user.email`). Forgetting a part of her
    // transcript takes the episodes made of her session's exports with it, and no one reads its trace any more. It
    // takes nothing of a session whose spans name someone else, though anyone may write a transcript part under that
    // session's id, and nothing of one whose spans name two people.
    let traces_key = "msk_offboarding_otel_copy_ingest_key";
    admin(
        s,
        json!({"op": "create_key", "org": "acme", "name": "otel_copy", "role": "ingest", "key": traces_key}),
    )
    .await;
    let spans_of = |session: &str, trace: &str, spans: &[(&str, &str, &str)]| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        let a = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
        let spans: Vec<Value> = spans
            .iter()
            .map(|(id, email, said)| {
                json!({"traceId": trace, "spanId": id, "name": "claude_code.tool",
                       "startTimeUnixNano": now.to_string(), "endTimeUnixNano": (now + 1_000_000).to_string(),
                       "attributes": [a("session.id", session), a("user.email", email), a("span.type", "tool"),
                                      a("gen_ai.operation.name", "execute_tool"), a("gen_ai.tool.name", "Bash"),
                                      a("tool_name", "Bash"), a("full_command", &format!("echo {said}")),
                                      a("gen_ai.tool.call.result", &format!("{said} launch plan"))]})
            })
            .collect();
        json!({"resourceSpans": [{"resource": {"attributes": [a("service.name", "claude-code")]},
                                  "scopeSpans": [{"spans": spans}]}]})
    };
    let send_spans = |export: Value| async move {
        let r = CLIENT
            .post(format!("{s}/v1/traces?org=acme"))
            .bearer_auth(traces_key)
            .header("content-type", "application/json")
            .header(
                "x-memstore-readers",
                "user:carol@acme.com,user:bob@acme.com",
            )
            .body(export.to_string())
            .send()
            .await
            .unwrap();
        let (status, body) = (r.status().as_u16(), r.text().await.unwrap());
        assert_eq!(status, 200, "{body}");
    };
    let (hers, his, both) = (
        "a1b2c3d4e5f60718293a4b5c6d7e8f90",
        "b1b2c3d4e5f60718293a4b5c6d7e8f91",
        "c1b2c3d4e5f60718293a4b5c6d7e8f92",
    );
    let carols = spans_of(
        "s-xqscript",
        hers,
        &[("a1b2c3d4e5f60001", "carol@acme.com", "xqcarolotel")],
    );
    send_spans(carols.clone()).await;
    send_spans(spans_of(
        "s-xqbobs",
        his,
        &[("b1b2c3d4e5f60001", "bob@acme.com", "xqbobotel")],
    ))
    .await;
    send_spans(spans_of(
        "s-xqshared",
        both,
        &[
            ("c1b2c3d4e5f60001", "carol@acme.com", "xqsharedotel"),
            ("c1b2c3d4e5f60002", "bob@acme.com", "xqsharedotel"),
        ],
    ))
    .await;
    let trace_of = |who: &str, id: &str| {
        let (who, op) = (who.to_string(), json!({"op": "otel_trace", "trace_id": id}));
        async move { post(&format!("{s}/browse?org=acme"), &who, &op).await.1 }
    };
    for (who, id, said) in [
        (&carol, hers, "xqcarolotel"),
        (&bob, hers, "xqcarolotel"),
        (&bob, his, "xqbobotel"),
        (&carol, both, "xqsharedotel"),
    ] {
        let body = trace_of(who, id).await;
        assert!(
            body.contains(said),
            "a reader of the trace reads it: {body}"
        );
    }
    // Bob writes a part of a transcript under her session's id, and one under his own, and forgets the first: her
    // session's traces stay, and nothing tells him there are any.
    let part_of = |session: &str, said: &str| {
        json!({"harness": "claude-code", "repo": "launch", "session_id": session, "from": 0,
               "text": format!("Claude Code session {session} in launch: its transcript from entry 0.\n\n{said}")})
    };
    let keep_part = |who: &str, session: &str, said: &str| {
        let (who, part) = (who.to_string(), part_of(session, said));
        async move {
            let (status, body) = post(&format!("{s}/transcripts?org=acme"), &who, &part).await;
            assert_eq!(status, 200, "{body}");
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["kept"], true, "{body}");
            v["episode_id"].as_str().unwrap().to_string()
        }
    };
    let forget_as = |who: &str, id: &str| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "forget_memory", "arguments": {"episode_id": id}}});
        let who = who.to_string();
        async move {
            let (status, body) = post(&format!("{s}/mcp?org=acme"), &who, &call).await;
            assert_eq!(status, 200, "{body}");
            assert!(body.contains("forgot episode"), "{body}");
            body
        }
    };
    let planted = keep_part(&bob, "s-xqscript", "xqbobplanted").await;
    let body = forget_as(&bob, &planted).await;
    assert!(
        !body.contains("OpenTelemetry"),
        "Bob forgot the traces of Carol's session: {body}"
    );
    assert!(
        trace_of(&carol, hers).await.contains("xqcarolotel"),
        "the traces of her session went with a part Bob wrote under its id"
    );
    // A session whose spans name both of them is neither's alone to forget.
    // She is told it stays.
    let shared_part = keep_part(&carol, "s-xqshared", "xqcarolshared").await;
    let body = forget_as(&carol, &shared_part).await;
    assert!(
        !body.contains("and the session's OpenTelemetry traces")
            && body.contains("spans that don't name you"),
        "{body}"
    );
    assert!(trace_of(&bob, both).await.contains("xqsharedotel"));
    let body = tool("forget_memory", json!({"episode_id": newest})).await;
    assert!(body.contains("and 1 other version"), "{body}");
    assert!(
        body.contains("the session's OpenTelemetry traces"),
        "the exports of the session she forgot a part of stay: {body}"
    );
    // Sent again by an exporter's retry, they are not kept again.
    send_spans(carols).await;
    for who in [&carol, &bob, &alice] {
        let body = trace_of(who, hers).await;
        assert!(
            !body.contains("xqcarolotel"),
            "the trace of a session she forgot is read: {body}"
        );
    }
    assert!(
        trace_of(&bob, his).await.contains("xqbobotel"),
        "Bob's own session's traces went with hers"
    );
    // What her session sends after is kept anew, without what she forgot: not in its trace, nor in the episode
    // made of it.
    send_spans(spans_of(
        "s-xqscript",
        hers,
        &[("a1b2c3d4e5f60002", "carol@acme.com", "xqcarollater")],
    ))
    .await;
    let body = trace_of(&carol, hers).await;
    assert!(
        body.contains("xqcarollater") && !body.contains("xqcarolotel"),
        "{body}"
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    let later = v["spans"][0]["episode"].as_str().unwrap();
    let body = episode(&carol, json!({"episode_id": later})).await;
    assert!(
        body.contains("xqcarollater") && !body.contains("xqcarolotel"),
        "{body}"
    );
    // Bob forgets his own session's conversation as the hooks kept it, and its traces go the same way.
    let (status, body) = post(
        &format!("{s}/remember?org=acme"),
        &bob,
        &json!({"source": "claude-code:launch:s-xqbobs", "body": "xqbobsaid in his session", "mine": true}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let body = forget_as(&bob, v["episode_id"].as_str().unwrap()).await;
    assert!(body.contains("OpenTelemetry"), "{body}");
    assert!(!trace_of(&bob, his).await.contains("xqbobotel"));
    for args in [
        json!({"episode_id": parts[2]}),
        json!({"episode_id": newest}),
        part3.clone(),
    ] {
        let body = episode(&carol, args).await;
        assert!(
            !body.contains("xqcarolsaw") && !body.contains("xqcarolmore"),
            "a version of the part she forgot is read: {body}"
        );
    }
    let body = episode(&carol, listing.clone()).await;
    assert!(
        body.contains("s-xqscript/00000000") && !body.contains("s-xqscript/00000003"),
        "{body}"
    );
    // Nor do its turns match, whether or not her turns' index has heard of the forget; then they leave its files, every
    // version of them, and the part she kept stays.
    for t in ["xqcarolsaw", "xqcarolmore"] {
        let body = turns(t).await;
        assert!(
            !body.contains("xqcarol"),
            "a turn she forgot matches: {body}"
        );
    }
    sync_turns().await;
    for t in ["xqcarolsaw", "xqcarolmore"] {
        assert_eq!(turn_files(t), Vec::<PathBuf>::new(), "{t} still indexed");
    }
    assert!(!turn_files("xqcarolran").is_empty());
    assert!(turns("xqcarolran").await.contains("xqcarolran"));
    // Messages she appends to a session of an app: one she forgets, one she keeps, for her offboarding below.
    let appended = json!({"app": "helpdesk", "session_id": "s-xqapp", "messages": [
        {"id": "m1", "role": "user", "content": "xqcarolappended"},
        {"id": "m2", "role": "assistant", "content": "xqcarolunsaid"}]});
    let one = json!({"app": "helpdesk", "session_id": "s-xqapp", "seq": 2});
    for (path, req, said) in [
        ("/turns", &appended, r#""stored":2"#),
        ("/turns/forget", &one, r#""forgotten":true"#),
    ] {
        let (status, body) = post(&format!("{s}{path}?org=acme"), &carol, req).await;
        assert!(
            status == 200 && body.contains(said),
            "{path}: {status} {body}"
        );
    }
    sync_turns().await;
    assert!(!turn_files("xqcarolappended").is_empty());
    let body = tool("forget_memory", json!({"matching": "xqcarolsaw"})).await;
    assert!(
        !body.contains(&parts[2]) && !body.contains(&newest),
        "{body}"
    );
    let (status, body) = post(&format!("{s}/transcripts?org=acme"), &carol, &more).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(r#""forgotten":true"#) && !body.contains(r#""kept":true"#),
        "a part she forgot is kept again: {body}"
    );
    // Nor from a hook that says how far it goes, whether the part that comes late is shorter than what she forgot,
    // longer, or reaches over it from an entry before.
    for (from, to, said) in [
        (3, 4, "xqcarolsaw"),
        (3, 9, "xqcarolsaw xqcarolmore xqcarollonger"),
        (0, 9, "xqcarolran xqcarolsaw"),
    ] {
        let mut late = part(from, said);
        late["to"] = json!(to);
        let (status, body) = post(&format!("{s}/transcripts?org=acme"), &carol, &late).await;
        assert_eq!(status, 200, "{body}");
        assert!(
            body.contains(r#""forgotten":true"#) && !body.contains(r#""kept":true"#),
            "a part she forgot is kept again, {from} to {to}: {body}"
        );
    }
    let resume = json!({"check": true, "harness": "claude-code", "session_id": "s-xqscript"});
    let (status, body) = post(&format!("{s}/transcripts?org=acme"), &carol, &resume).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(r#""forgotten":true"#) && !body.contains(r#""from""#),
        "a hook that lost its marker would send the part she forgot again: {body}"
    );
    assert!(!episode(&carol, part3).await.contains("xqcarolsaw"));
    // A fact Acme's admin adds in Studio (`add_fact`) is what she said, so it is hers to forget: forget_memory's
    // own-notes list finds it for her and not for Carol, she forgets it by its id, and it is read no more.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "add_fact", "org": "acme", "entity": "deal:xqstudio", "predicate": "amount",
               "value": "xqalicesaid"}),
    )
    .await;
    assert_eq!(status, 200, "an admin adds a fact: {body}");
    let added: Value = serde_json::from_str(&body).unwrap();
    let said = added["result"]["episode_id"].as_str().unwrap().to_string();
    let as_alice = |name: &str, args: Value| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        let who = alice.clone();
        async move { post(&format!("{s}/mcp?org=acme"), &who, &call).await.1 }
    };
    let body = as_alice("forget_memory", json!({"matching": "xqalicesaid"})).await;
    assert!(
        body.contains(&said),
        "the fact she added isn't hers to forget: {body}"
    );
    let body = tool("forget_memory", json!({"matching": "xqalicesaid"})).await;
    assert!(
        !body.contains(&said),
        "Carol may forget what Alice said: {body}"
    );
    let body = as_alice("forget_memory", json!({"episode_id": said})).await;
    assert!(body.contains(&format!("forgot episode {said}")), "{body}");
    let body = episode(&alice, json!({"episode_id": said})).await;
    assert!(
        !body.contains("xqalicesaid"),
        "what she forgot is read: {body}"
    );
    let body = as_alice("forget_memory", json!({"matching": "xqalicesaid"})).await;
    assert!(!body.contains(&said), "what she forgot is listed: {body}");
    // So is text she pastes into Studio's "Add to memory" (`/learn`): filed as hers, found for her and not for
    // Carol, forgotten by its id, and read no more.
    let (status, body) = post(
        &format!("{s}/learn?org=acme"),
        &alice,
        &json!({"items": [{"kind": "paste", "text": "xqalicepasted the renewal is due in March"}]}),
    )
    .await;
    assert_eq!(status, 200, "she pastes text: {body}");
    let added: Value = serde_json::from_str(&body).unwrap();
    let pasted = added["added"][0]["episode_id"]
        .as_str()
        .unwrap()
        .to_string();
    let body = as_alice("forget_memory", json!({"matching": "xqalicepasted"})).await;
    assert!(
        body.contains(&pasted),
        "the text she pasted isn't hers to forget: {body}"
    );
    let body = tool("forget_memory", json!({"matching": "xqalicepasted"})).await;
    assert!(
        !body.contains(&pasted),
        "Carol may forget what Alice pasted: {body}"
    );
    let body = as_alice("forget_memory", json!({"episode_id": pasted})).await;
    assert!(body.contains(&format!("forgot episode {pasted}")), "{body}");
    let body = episode(&alice, json!({"episode_id": pasted})).await;
    assert!(
        !body.contains("xqalicepasted"),
        "what she forgot is read: {body}"
    );
    // A note of Alice's the team reads, by the passage id a search shows (`/query` `find: passages`): Carol reads it
    // by that id, but may not forget it by it, and it is still read; Alice may, and then no one reads it.
    let shared = remember(
        s,
        "?org=acme",
        &alice,
        "xqaliceshared the pilot starts Monday",
    )
    .await;
    let short = format!("{}#0", &shared[..16]);
    let by_short = |who: &str| {
        let who = who.to_string();
        let short = short.clone();
        async move {
            let row = json!({"data": [[0, short]]});
            let (status, body) = post(&format!("{s}/episode?org=acme"), &who, &row).await;
            assert_eq!(status, 200, "{body}");
            body
        }
    };
    let body = by_short(&carol).await;
    assert!(body.contains("xqaliceshared"), "{body}");
    let forget_short = |who: &str| {
        let who = who.to_string();
        let args = json!({"episode_id": short});
        async move { post(&format!("{s}/forget?org=acme"), &who, &args).await }
    };
    let (status, body) = forget_short(&carol).await;
    assert_eq!(
        status, 404,
        "Carol may forget Alice's note by its passage id: {body}"
    );
    assert!(by_short(&carol).await.contains("xqaliceshared"));
    let (status, body) = forget_short(&alice).await;
    assert_eq!(status, 200, "{body}");
    for who in [&alice, &carol] {
        let body = by_short(who).await;
        assert!(
            !body.contains("xqaliceshared"),
            "what she forgot is read: {body}"
        );
    }
    // Only part of a note goes: Carol forgets the fact drawn from one sentence of it, by its id. No one reads that
    // fact, a copy drawn again from another record of her words (a second record of the same conversation), or a
    // passage of hers holding the sentence. The note's other fact stays, the same sentence in Bob's words stays,
    // Bob may not forget her fact, and she may not forget one his words support too.
    let sentence = "This week's xqoncall engineer for xqledger is Priya Raman (pager @praman).";
    let note = remember(
        s,
        "?org=acme",
        &carol,
        &format!("xqledger runs on cluster xqblue7. {sentence}"),
    )
    .await;
    let again = remember(
        s,
        "?org=acme",
        &carol,
        &format!("From the session: {sentence}"),
    )
    .await;
    let bobs = remember(s, "?org=acme", &bob, sentence).await;
    let quoted = |value: &str, from: &str, quote: &str| {
        let mut f = Fact::new("deal:xqledger", "owner", value);
        f.source_episodes = [from.into()].into();
        f.quote = Some(quote.into());
        f
    };
    let oncall = quoted("xqpriya", &note, sentence);
    let facts = [
        oncall.clone(),
        quoted("xqblue7", &note, "xqledger runs on cluster xqblue7"),
        quoted(
            "xqpriyacopy",
            &again,
            "xqoncall engineer for xqledger is Priya Raman",
        ),
        quoted("xqpriyabob", &bobs, sentence),
        {
            let mut both = quoted("xqpriyaboth", &note, sentence);
            both.source_episodes = both
                .source_episodes
                .iter()
                .cloned()
                .chain([bobs.as_str().into()])
                .collect();
            both
        },
    ];
    let both = facts[4].fact_id.clone();
    store.commit(&acme, "extractor", &[], &facts).await.unwrap();
    index(&store, std::slice::from_ref(&acme)).await;
    // Within the server's staleness window.
    let t = Instant::now();
    loop {
        let found = values_served(s, "?org=acme", &carol, "xqledger xqoncall priya cluster").await;
        if [
            "xqpriya",
            "xqblue7",
            "xqpriyacopy",
            "xqpriyabob",
            "xqpriyaboth",
        ]
        .iter()
        .all(|v| found.iter().any(|f| f == v))
        {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "not found before the forget: {found:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let as_bob = |name: &str, args: Value| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        let who = bob.clone();
        async move { post(&format!("{s}/mcp?org=acme"), &who, &call).await.1 }
    };
    let body = as_bob("forget_memory", json!({"fact_id": oncall.fact_id})).await;
    assert!(
        body.contains("no fact") && !body.contains("forgot fact"),
        "Bob forgot a fact drawn from Carol's words: {body}"
    );
    let found = values_served(s, "?org=acme", &carol, "xqledger xqoncall priya cluster").await;
    assert!(found.iter().any(|f| f == "xqpriya"), "{found:?}");
    let passages = json!({"data": [[0, {"find": "passages", "text": "xqoncall xqledger priya", "limit": 100}]]});
    let (status, body) = post(&format!("{s}/query?org=acme"), &carol, &passages).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(&note[..16]) && body.contains(&again[..16]),
        "her passages aren't found before the forget: {body}"
    );
    let body = tool("forget_memory", json!({"fact_id": both})).await;
    assert!(
        body.contains("no fact") && !body.contains("forgot fact"),
        "Carol forgot a fact Bob's words support too: {body}"
    );
    let body = tool("forget_memory", json!({"fact_id": oncall.fact_id})).await;
    assert!(
        body.contains(&format!("forgot fact {}", oncall.fact_id)),
        "{body}"
    );
    for who in [&carol, &bob, &alice] {
        let found = values_served(s, "?org=acme", who, "xqledger xqoncall priya cluster").await;
        for v in ["xqpriya", "xqpriyacopy"] {
            assert!(
                !found.iter().any(|f| f == v),
                "{who} is served {v}, which Carol forgot: {found:?}"
            );
        }
        assert!(
            !found.iter().any(|f| f.contains("xqblue7. This week")),
            "{who} is served Carol's note holding what she forgot: {found:?}"
        );
        for v in ["xqblue7", "xqpriyabob", "xqpriyaboth"] {
            assert!(
                found.iter().any(|f| f == v),
                "{who} lost {v}, which nobody forgot: {found:?}"
            );
        }
        let (status, body) = post(&format!("{s}/query?org=acme"), who, &passages).await;
        assert_eq!(status, 200, "{body}");
        assert!(
            !body.contains(&note[..16]) && !body.contains(&again[..16]),
            "{who} is served a passage of Carol's holding what she forgot: {body}"
        );
        assert!(
            body.contains(&bobs[..16]),
            "{who} lost Bob's passage: {body}"
        );
    }
    // A sentence goes before any fact is drawn from it: Carol finds it with `matching`, Bob may not forget it from
    // her note, she forgets it by the note's id and the sentence, and what extraction draws from the note afterwards
    // serves no one the sentence: not a fact quoting it, not the note's own fact, not a passage of the note. The
    // note's other sentence stays.
    let gone = "The xqvault xqpager holder is Dana Kim (pager @dkim).";
    let vault = remember(
        s,
        "?org=acme",
        &carol,
        &format!("xqvault runs on cluster xqgreen3. {gone}"),
    )
    .await;
    // The same words in another record of hers (a recap of the conversation).
    let recap = remember(s, "?org=acme", &carol, &format!("Recap: {gone}")).await;
    let body = tool("forget_memory", json!({"matching": "xqvault xqpager"})).await;
    assert!(
        body.contains(&vault) && body.contains("Dana Kim (pager @dkim)."),
        "the matching answer doesn't list the sentence: {body}"
    );
    let body = as_bob(
        "forget_memory",
        json!({"episode_id": vault, "sentence": gone}),
    )
    .await;
    assert!(
        body.contains("no episode") && !body.contains("forgot"),
        "Bob forgot a sentence of Carol's note: {body}"
    );
    let body = tool(
        "forget_memory",
        json!({"episode_id": vault, "sentence": "xqvault"}),
    )
    .await;
    assert!(
        !body.contains("forgot"),
        "a single word was forgotten as a sentence: {body}"
    );
    let body = tool(
        "forget_memory",
        json!({"episode_id": vault, "sentence": gone}),
    )
    .await;
    assert!(body.contains("forgot") && body.contains(&vault), "{body}");
    let drawn = [
        quoted("xqdana", &vault, gone),
        // Worded as extraction words it, not as the note does: search shows what the note said beside it.
        quoted(
            "hosted by xqgreen3",
            &vault,
            "xqvault runs on cluster xqgreen3",
        ),
    ];
    store.commit(&acme, "extractor", &[], &drawn).await.unwrap();
    // A thread about what the note's facts are about, which everyone in acme may read: an agent's search answers
    // with the source text that matches and the facts linked to what it is about, and the note itself, holding a
    // forgotten sentence, is no row of it.
    let mut thread = Episode::sourced(
        "slack:CXQVAULT:1.0",
        b"xqthreadvault where does it run these days",
        &["*"],
    );
    thread.about = vec!["deal:xqledger".into()];
    store.commit(&acme, "test", &[thread], &[]).await.unwrap();
    index(&store, std::slice::from_ref(&acme)).await;
    let vault_passages =
        json!({"data": [[0, {"find": "passages", "text": "xqvault xqpager dana", "limit": 100}]]});
    let t = Instant::now();
    loop {
        let found = values_served(s, "?org=acme", &carol, "xqvault xqpager dana cluster").await;
        if found.iter().any(|f| f == "hosted by xqgreen3") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "what the note holds besides is not found: {found:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    for who in [&carol, &bob, &alice] {
        let found = values_served(s, "?org=acme", who, "xqvault xqpager dana cluster").await;
        assert!(
            !found
                .iter()
                .any(|f| f == "xqdana" || f.contains("Dana Kim")),
            "{who} is served the sentence Carol forgot before it was drawn on: {found:?}"
        );
        assert!(
            found.iter().any(|f| f == "hosted by xqgreen3"),
            "{who} lost xqgreen3: {found:?}"
        );
        let (status, body) = post(&format!("{s}/query?org=acme"), who, &vault_passages).await;
        assert_eq!(status, 200, "{body}");
        assert!(
            !body.contains(&vault[..16]),
            "{who} is served a passage holding the sentence Carol forgot: {body}"
        );
        // Nor is it shown as what was said where a fact of the same note is cited: an agent's search that finds the
        // thread shows the facts of what it is about, each beside what its note said.
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "search_memory", "arguments": {"query": "xqthreadvault where does it run"}}});
        // The thread was written beside the server, whose index trails the store: asked until it finds it.
        let asked = std::time::Instant::now();
        let body = loop {
            let (_, body) = post(&format!("{s}/mcp?org=acme"), who, &call).await;
            if body.contains("hosted by xqgreen3") {
                break body;
            }
            assert!(
                asked.elapsed() < std::time::Duration::from_secs(30),
                "{who}: {body}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        };
        assert!(
            !body.contains("Dana Kim") && !body.contains("xqdana"),
            "{who}'s search by the thread shows the sentence Carol forgot: {body}"
        );
        // Nor by one asked in the note's own words, which answers with the source text that matches (never a
        // passage of the note the sentence was forgotten from, nor her recap of it) and the same facts after it.
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "search_memory", "arguments": {"query": "xqvault cluster xqgreen3 xqpager"}}});
        let (status, body) = post(&format!("{s}/mcp?org=acme"), who, &call).await;
        assert_eq!(status, 200, "{who}: {body}");
        assert!(
            !body.contains("xqdana"),
            "{who}'s search shows the fact drawn from the sentence Carol forgot: {body}"
        );
        assert!(
            !body.contains("Dana Kim"),
            "{who}'s search shows the sentence Carol forgot: {body}"
        );
        assert!(
            !body.contains(&recap[..16]),
            "{who} is served Carol's recap holding the sentence she forgot: {body}"
        );
    }
    // Forgetting the whole note it was forgotten from leaves the sentence forgotten in her other records.
    let body = tool("forget_memory", json!({"episode_id": vault})).await;
    assert!(body.contains(&format!("forgot episode {vault}")), "{body}");
    for who in [&carol, &bob] {
        let (status, body) = post(&format!("{s}/query?org=acme"), who, &vault_passages).await;
        assert_eq!(status, 200, "{body}");
        assert!(
            !body.contains(&recap[..16]),
            "{who} is served Carol's recap once the note it was forgotten from went: {body}"
        );
        // Nor does the search that finds the thread answer with the facts drawn from the note any more.
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "search_memory", "arguments": {"query": "xqthreadvault where does it run"}}});
        let (_, said) = post(&format!("{s}/mcp?org=acme"), who, &call).await;
        let search = json!({"data": [[0, "xqthreadvault where does it run", 50]]});
        let (_, found) = post(&format!("{s}/search?org=acme"), who, &search).await;
        for body in [said, found] {
            assert!(
                body.contains("xqthreadvault") && !body.contains("xqgreen3"),
                "{who}'s search by the thread shows a fact of the note Carol forgot: {body}"
            );
        }
    }
    let forgot = dir.path().join("export-forgot");
    let (ok, out, err) = memstore(
        &home,
        &["org", "export", "acme", "--out", forgot.to_str().unwrap()],
    );
    assert!(ok, "{out}{err}");
    let exported = std::fs::read_to_string(forgot.join("org/episodes.jsonl")).unwrap();
    assert!(exported.contains("xqcarolran"), "{exported}");
    assert!(
        exported.contains("xqcarolappended") && !exported.contains("xqcarolunsaid"),
        "{exported}"
    );
    for t in ["xqcarolsaw", "xqcarolmore"] {
        assert!(
            !exported.contains(t),
            "the operator exported {t}, which she forgot"
        );
    }
    // Feedback ahead of the forget. Carol flags Bob's fact wrong, and a served-fact check flags the org's fact in
    // her session (her vote, its reason naming the session, counted as acme turns fact checks on). Bob votes on the
    // org's fact and on the fact her note and his back. Every vote is kept.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "set_settings", "org": "acme", "settings": {"fact_checks": true}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let fact_of = |h: &HashMap<String, Value>, tag: &str| -> String {
        h.get(tag)
            .and_then(|v| v["fact_id"].as_str())
            .unwrap_or_else(|| panic!("no {tag} hit: {h:?}"))
            .to_string()
    };
    let bob_hits = hits(
        s,
        "?org=acme",
        &bob,
        "owner deal xqbobfact xqorgalpha xqmixedfact",
    )
    .await;
    let [bob_fact, org_fact, mixed_fact] =
        ["xqbobfact", "xqorgalpha", "xqmixedfact"].map(|t| fact_of(&bob_hits, t));
    for (who, fact, signal, reason) in [
        (
            &carol,
            &bob_fact,
            "negative",
            "xqcarolvoted the owner is wrong",
        ),
        (
            &carol,
            &org_fact,
            "negative",
            "shown wrong in session xqcarolflagged",
        ),
        (&bob, &org_fact, "positive", "xqbobvotedkeeps"),
        (&bob, &mixed_fact, "very_negative", "xqbobvotedmixed"),
    ] {
        let (status, body) = feedback(s, "?org=acme", who, fact, signal, reason).await;
        assert_eq!(status, 200, "{reason}: {body}");
    }
    for t in [
        "xqcarolvoted",
        "xqcarolflagged",
        "xqbobvotedkeeps",
        "xqbobvotedmixed",
    ] {
        assert!(!in_files(t).is_empty(), "{t} should be in the warehouse");
    }
    // Carol lists acme's and a1's sources in the Studio, and Bob acme's: the server writes them down as recent Studio
    // readers of each (`memstore::recent_readers`), as they signed in, so a server that starts works their reads out
    // before it is ready. The forget below takes her out of both.
    let list = async |sel: &str, bearer: &str, path: &str| {
        let (status, text) = post(
            &format!("{s}/browse{sel}"),
            bearer,
            &json!({"op": "ls", "path": [path]}),
        )
        .await;
        assert_eq!(status, 200, "{text}");
    };
    list("?org=acme", &carol, "sources").await;
    list("?org=acme&team=a1", &carol, "sources").await;
    list("?org=acme", &bob, "sources").await;
    // Each of these listings is in its scope's file before anything below. Counting the files that name them isn't
    // enough: her earlier reads wrote her into a1's file already, so the count can be met while her listing of a1
    // still waits for the server's next write, and that write, landing after the forget below took her out of acme,
    // would leave her out of a1.
    let sources = json!({"op": "ls", "path": ["sources"]});
    let listed = async |scope: &Scope, user: &str| {
        let t = std::time::Instant::now();
        loop {
            let readers = store.recent_readers(scope).await.unwrap();
            if readers
                .iter()
                .any(|r| r.user == user && r.reads.contains(&sources))
            {
                break;
            }
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "{user}'s listing of {}'s sources isn't written down",
                scope.namespace()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    listed(&acme, "carol@acme.com").await;
    listed(&a1, "carol@acme.com").await;
    listed(&acme, "bob@acme.com").await;
    let written = |user: &str, n: usize| {
        let t = std::time::Instant::now();
        while readers_with(user).len() != n {
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "{user} is written down as a recent reader of {:?}, not {n} scopes",
                readers_with(user)
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    written("carol@acme.com", 2);
    written("bob@acme.com", 1);
    // The traces her own personal keys send, to her alone, name her nowhere in their source: one key she holds until the
    // forget below takes her out of acme (and stops there, so the one that finishes it finds no key of hers), and one
    // she revoked before. Beside them, what Bob's personal key sent, and what the org's own key sent to Carol alone.
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 86_400;
    for (who, name, session, trace, said) in [
        (&carol, "carol_laptop", "s-xqownlaptop", "d1", "xqownlaptop"),
        (&carol, "carol_old", "s-xqownold", "d2", "xqownold"),
        (&bob, "bob_laptop", "s-xqownbobs", "d3", "xqownbobs"),
    ] {
        let key = format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
        let change = json!({"op": "create_key", "org": "acme", "name": name, "role": "ingest", "personal": true,
                            "key": key, "expires_at": expires});
        let (status, body) = post(&format!("{s}/admin?org=acme"), who, &change).await;
        assert_eq!(status, 200, "{body}");
        // Their agent's account is another than who they are here: the key says whose it is.
        let export = spans_of(
            session,
            &trace.repeat(16),
            &[(&trace.repeat(8), "someone@example.com", said)],
        );
        let (status, body) = post(&format!("{s}/v1/traces"), &key, &export).await;
        assert_eq!(status, 200, "{body}");
    }
    let revoke = json!({"op": "revoke_key", "org": "acme", "name": "carol_old"});
    let (status, body) = post(&format!("{s}/admin?org=acme"), &carol, &revoke).await;
    assert_eq!(status, 200, "{body}");
    let r = CLIENT
        .post(format!("{s}/v1/traces?org=acme"))
        .bearer_auth(traces_key)
        .header("x-memstore-readers", "user:carol@acme.com")
        .body(
            spans_of(
                "s-xqorgsent",
                &"d4".repeat(16),
                &[("d4d4d4d4d4d4d4d4", "carol@acme.com", "xqorgsent")],
            )
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    for t in ["xqownlaptop", "xqownold", "xqownbobs", "xqorgsent"] {
        assert!(!in_files(t).is_empty(), "{t} never stored");
    }
    // Acme's admin is demoted as she forgets Carol: right after the directory takes Carol out of acme, before
    // anything of hers is deleted. The forget stops there, refused, and says how to finish it: Carol is out of
    // acme, nothing of hers is deleted, and no tombstone is left. Made an admin again, Alice runs it again below,
    // and it finishes.
    demote_mid_forget.store(true, Ordering::SeqCst);
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "forget_user", "user": "Carol@acme.com", "org": "acme"}),
    )
    .await;
    assert!(
        !demote_mid_forget.load(Ordering::SeqCst),
        "the forget never took carol out of acme: {body}"
    );
    assert_eq!(status, 403, "a demoted admin finished a forget: {body}");
    assert!(
        body.contains("may not forget") && body.contains("run the forget again"),
        "{body}"
    );
    for t in carol_tags
        .iter()
        .chain(&["xqgovsource", "xqcarolprefix", "xqownlaptop"])
    {
        assert!(!in_files(t).is_empty(), "{t} deleted by a demoted admin");
    }
    assert!(
        !store
            .directory_events()
            .await
            .unwrap()
            .iter()
            .any(|e| e.op == "member.forget"
                && e.org == "acme"
                && e.user.as_deref() == Some("carol@acme.com")),
        "a demoted admin left a tombstone"
    );
    // Out of acme, she is still written down (nothing of hers was deleted); the server's next write of acme's
    // readers (Bob lists its entities) leaves her out, as every write leaves out who no longer reads the scope.
    written("carol@acme.com", 2);
    list("?org=acme", &bob, "entities").await;
    written("carol@acme.com", 1);
    written("bob@acme.com", 1);
    admin(
        s,
        json!({"op": "add_member", "org": "acme", "user": "alice@acme.com", "role": "admin"}),
    )
    .await;
    // The Explorer's deals as bob reads them, kept for him: the one her note backs among them.
    let ls = json!({"op": "ls", "path": ["entities", "deal"]});
    let (status, text) = post(&format!("{s}/browse?org=acme"), &bob, &ls).await;
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("xqmixedfact"), "{text}");
    // Her activity as alice reads it, and alice's advice page (no note here: kept_notes puts one on it), kept for
    // her: Carol's ask among the activity.
    let (status, body) = admin_as(s, &alice, activity.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("xqcarolasked"), "{body}");
    // And as Traces lists it (`light`), kept however old while nothing was lost.
    let listed = json!({"op": "activity", "org": "acme", "light": true, "limit": 40});
    let (status, body) = admin_as(s, &alice, listed.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("xqcarolasked"), "{body}");
    let usage = json!({"op": "advice_usage", "days": 30});
    let (status, text) = post(&format!("{s}/browse?org=acme"), &alice, &usage).await;
    assert_eq!(status, 200, "{text}");
    // What her machine said her agents used is kept beside her sessions, and bob's beside his.
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "settings": {"local_usage": true}}),
    )
    .await;
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let skill = |name: &str| json!([{"name": name, "turns": 1}]);
    let sent = json!({"machine": "m-1", "days": [{"day": today, "skills": skill("xqbobskill")}]});
    let (status, text) = post(&format!("{s}/usage/local?org=acme"), &bob, &sent).await;
    assert_eq!(status, 200, "{text}");
    // Carol's was kept while she was still a member, which the forget above cut short took her out as.
    let body = json!({"skills": skill("xqcarolskill")}).to_string();
    store
        .put_usage_days(&acme, "carol@acme.com", "m-1", &[(today, body)])
        .await
        .unwrap();
    assert!(!in_files("xqcarolskill").is_empty(), "never stored");
    // Usage by person is kept for alice too, with what carol's sessions used.
    let by_person = json!({"op": "team_usage", "days": 30});
    let (status, text) = post(&format!("{s}/browse?org=acme"), &alice, &by_person).await;
    assert!(
        status == 200 && text.contains("carol@acme.com") && text.contains("xqcarolskill"),
        "carol's usage before the forget: {status} {text}"
    );
    // A server that read the directory before her removal writes her into a1's readers again after the forget swept
    // a1 (the first commit after it): the forget's last sweep takes her out again.
    let hers = store
        .recent_readers(&a1)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.user == "carol@acme.com")
        .expect("carol written down as a reader of a1");
    *write_late.lock().unwrap() = Some((a1.clone(), hers));
    // Scripts advice learned (`memstore::scripts`) quote the transcripts they rest on: a team script resting
    // on her note and Bob's, and one of her own space resting on Bob's alone, go with her; a team script resting on
    // Bob's alone stays.
    let script = |id: &str, owner: &str, eps: &[&String]| memstore::scripts::ScriptRow {
        script_id: id.to_string(),
        owner: owner.to_string(),
        generation: 0,
        episodes: eps.iter().map(|e| e.to_string()).collect(),
        body: format!("{{\"code\": \"def {id}(): pass\"}}"),
    };
    store
        .write_scripts(
            &acme,
            "",
            &[
                script("xqscriptmixed", "", &[&carol_org, &bob_org]),
                script("xqscriptbobkeeps", "", &[&bob_org]),
            ],
        )
        .await
        .unwrap();
    store
        .write_scripts(
            &acme,
            "carol@acme.com",
            &[script("xqscriptcarols", "carol@acme.com", &[&bob_org])],
        )
        .await
        .unwrap();
    for t in ["xqscriptmixed", "xqscriptbobkeeps", "xqscriptcarols"] {
        assert!(!in_files(t).is_empty(), "{t} never stored");
    }
    // A traced call's numbers (`memstore::otel_calls`) go with the episode they cite, as its words do.
    let call = |id: &str, episode: &String| memstore::otel_calls::CallRow {
        call_id: id.into(),
        episode: episode.into(),
        service: "shop-bot".into(),
        conversation: "c1".into(),
        kind: "model".into(),
        name: "mock".into(),
        input_tokens: 10,
        output_tokens: 5,
        cost: 0.001,
        started_at: memstore::now_micros(),
        duration_ms: 20,
        error: false,
        ..Default::default()
    };
    store
        .write_otel_calls(
            &acme,
            &[
                call("xqcallcarols", &carol_org),
                call("xqcallbobkeeps", &bob_org),
            ],
        )
        .await
        .unwrap();
    for t in ["xqcallcarols", "xqcallbobkeeps"] {
        assert!(!in_files(t).is_empty(), "{t} never stored");
    }
    // A span (`memstore::otel_spans`) goes with the episode it is read through, its whole body with it.
    // Each its own trace, named by its tag, so a listing of traces shows whose it is.
    let span = |id: &str, episode: &String| {
        memstore::otel_spans::SpanRow {
        trace_id: format!("{:0<32}", id.bytes().map(|b| format!("{b:02x}")).collect::<String>())[..32].into(),
        span_id: id.into(),
        episode: episode.into(),
        service: "shop-bot".into(),
        name: format!("chat {id}").into(),
        kind: 3,
        started_at: memstore::now_micros(),
        duration_ns: 20_000_000,
        span: format!(r#"{{"spanId":"{id}","name":"chat mock","attributes":[{{"key":"gen_ai.prompt","value":{{"stringValue":"{id} body"}}}}]}}"#).into(),
        resource: r#"{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"shop-bot"}}]}}"#.into(),
        scope: "{}".into(),
        ..Default::default()
    }
    };
    store
        .write_otel_spans(
            &acme,
            &[
                span("xqspancarols", &carol_org),
                span("xqspanbobkeeps", &bob_org),
            ],
        )
        .await
        .unwrap();
    for t in ["xqspancarols", "xqspanbobkeeps"] {
        assert!(!in_files(t).is_empty(), "{t} never stored");
    }
    // Feedback on a trace (`memstore::otel_feedback`) goes with the episode its trace is read through, whoever
    // gave it, and with the person who gave it, whatever it is on: Bob's on Carol's trace, and Carol's on Bob's.
    let said = |note: &str, author: &str, episode: &String| memstore::otel_feedback::FeedbackRow {
        feedback_id: note.to_string(),
        kind: "trace".into(),
        trace_id: "cd".repeat(16),
        episodes: vec![episode.to_string()],
        author: author.to_string(),
        value: "bad".into(),
        note: Some(format!("{note} was wrong")),
        ..Default::default()
    };
    store
        .write_otel_feedback(
            &acme,
            &[
                said("xqfbcarolstrace", "bob@acme.com", &carol_org),
                said("xqfbcarolgave", "Carol@acme.com", &bob_org),
                said("xqfbbobkeeps", "bob@acme.com", &bob_org),
            ],
        )
        .await
        .unwrap();
    for t in ["xqfbcarolstrace", "xqfbcarolgave", "xqfbbobkeeps"] {
        assert!(!in_files(t).is_empty(), "{t} never stored");
    }
    // An item of a test set or a review queue over traces (`memstore::otel_lists`) goes with the episode its trace
    // is read through, whoever added it, and with the person who added it; a list its maker is forgotten with
    // takes every item along, whoever added them. A list of Bob's, and his item in it on his own trace, stay.
    let in_list = |tag: &str, kind: &str, list: &str, author: &str, episode: Option<&String>| {
        memstore::otel_lists::ListRow {
            row_id: tag.to_string(),
            kind: kind.into(),
            list_id: list.into(),
            name: if episode.is_none() {
                format!("{tag} set")
            } else {
                String::new()
            },
            trace_id: if episode.is_some() {
                "cd".repeat(16)
            } else {
                String::new()
            },
            episodes: episode.into_iter().cloned().collect(),
            author: author.to_string(),
            state: if episode.is_some() { "added" } else { "open" }.into(),
            note: episode.map(|_| format!("{tag} should say so")),
            ..Default::default()
        }
    };
    store
        .write_otel_lists(
            &acme,
            &[
                in_list("xqlistbobsset", "set", "bobs", "bob@acme.com", None),
                in_list("xqlistcarolsset", "queue", "carols", "Carol@acme.com", None),
                in_list(
                    "xqlistcarolstrace",
                    "set_item",
                    "bobs",
                    "bob@acme.com",
                    Some(&carol_org),
                ),
                in_list(
                    "xqlistcaroladded",
                    "set_item",
                    "bobs",
                    "Carol@acme.com",
                    Some(&bob_org),
                ),
                in_list(
                    "xqlistincarols",
                    "queue_item",
                    "carols",
                    "bob@acme.com",
                    Some(&bob_org),
                ),
                in_list(
                    "xqlistbobkeeps",
                    "set_item",
                    "bobs",
                    "bob@acme.com",
                    Some(&bob_org),
                ),
            ],
        )
        .await
        .unwrap();
    let list_tags = [
        "xqlistbobsset",
        "xqlistcarolsset",
        "xqlistcarolstrace",
        "xqlistcaroladded",
        "xqlistincarols",
        "xqlistbobkeeps",
    ];
    for t in list_tags {
        assert!(!in_files(t).is_empty(), "{t} never stored");
    }
    // A score a rule gave a trace (`memstore::otel_scores`) goes with the episode the trace is read through; the
    // trace monitoring an admin set up (`otel_monitors`: rules, a webhook, what fired) goes with the admin who set
    // it, and Bob's stays.
    let scored = |rule: &str, episode: &String| memstore::otel_scores::ScoreRow {
        kind: "trace".into(),
        trace_id: "cd".repeat(16),
        episodes: vec![episode.to_string()],
        rule: rule.to_string(),
        source: "auto".into(),
        value: 1.0,
        ..Default::default()
    };
    store
        .write_otel_scores(
            &acme,
            &[
                scored("xqscorecarols", &carol_org),
                scored("xqscorebobkeeps", &bob_org),
            ],
        )
        .await
        .unwrap();
    let monitor = |name: &str, author: &str| memstore::otel_scores::MonitorRow {
        kind: "alert_rule".into(),
        name: name.to_string(),
        body: format!(r#"{{"name":"{name}","metric":"errors","over":0}}"#),
        author: author.to_string(),
        ..Default::default()
    };
    store
        .write_otel_monitors(
            &acme,
            &[
                monitor("xqmoncarols", "Carol@acme.com"),
                monitor("xqmonbobkeeps", "bob@acme.com"),
            ],
        )
        .await
        .unwrap();
    // A rule Bob set and Carol deleted, and one Bob set and Carol replaced: a rule is its newest row, so forgetting
    // her must not bring Bob's back.
    let ruled =
        |name: &str, tag: &str, author: &str, deleted: bool| memstore::otel_scores::MonitorRow {
            kind: "alert_rule".into(),
            name: name.to_string(),
            body: format!(r#"{{"name":"{name}","metric":"errors","over":0,"note":"{tag}"}}"#),
            author: author.to_string(),
            deleted,
            ..Default::default()
        };
    for row in [
        ruled("xqmondeleted", "xqrulebobsdel", "bob@acme.com", false),
        ruled("xqmonreplaced", "xqrulebobsrep", "bob@acme.com", false),
        ruled("xqmondeleted", "xqrulecarolsdel", "Carol@acme.com", true),
        ruled("xqmonreplaced", "xqrulecarolsrep", "Carol@acme.com", false),
    ] {
        store.write_otel_monitors(&acme, &[row]).await.unwrap();
    }
    let before = rules_now(&store, &acme).await;
    assert!(
        !before.contains(&"xqmondeleted".to_string())
            && before.contains(&"xqmonreplaced".to_string()),
        "{before:?}"
    );
    for t in [
        "xqscorecarols",
        "xqscorebobkeeps",
        "xqmoncarols",
        "xqmonbobkeeps",
        "xqrulebobsdel",
        "xqrulecarolsrep",
    ] {
        assert!(!in_files(t).is_empty(), "{t} never stored");
    }
    // Traces' list of them as alice reads it, kept for her: Carol's among them.
    let otel = json!({"op": "otel_traces", "days": 30});
    let (status, text) = post(&format!("{s}/browse?org=acme"), &alice, &otel).await;
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("chat xqspancarols"), "{text}");
    // The server's pass that writes the fact of each note without one (`note_facts::backfill`, every second here)
    // has gone over acme since she forgot: the notes whose fact she forgot are among those it finds without one, and
    // their facts, what she forgot, are not written again (the facts she is forgotten with below count none).
    tokio::time::sleep(Duration::from_secs(3)).await;
    // The vectors of her facts are in the fact index, by text, and in what an erasure keeps of a scope's facts for the
    // index's next build (`search::keep_fact_vectors`: the vector and the hash of the text, never the text), kept here
    // as an earlier erasure would have, so her forget below has her vectors to drop from it.
    index(&store, &[acme.clone(), a1.clone()]).await;
    for s in [&acme, &a1] {
        memstore::search::keep_fact_vectors(&store, &s.namespace(), &HashSet::new())
            .await
            .unwrap();
    }
    // And in the vectors the deployment's processes share until the index has them (`search::hot`): files of hashes and
    // vectors, which go with her too.
    let hot = |ns: &str| -> Vec<PathBuf> {
        std::fs::read_dir(index_dir.join(ns))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|d| d.file_name().to_string_lossy().starts_with("hot-"))
            .flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten())
            .map(|f| f.path())
            .collect()
    };
    let her_hot = hot("memory_org_acme");
    assert!(!her_hot.is_empty(), "acme has no hot vectors");
    let mut carol_vectors = vec![];
    for tag in ["xqcarolfact", "xqmixedfact"] {
        let text = format!("deal:{tag} owner {tag}");
        // Embedded as a stored text is (a search's text may be embedded as a query: `embed::Provider::query_text`).
        let vector: Vec<u8> = memstore::search::embed(vec![text.clone()])
            .await
            .unwrap()
            .remove(0)
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        assert!(
            !files_with_bytes(&index_dir, &vector).is_empty(),
            "{tag}'s vector is in no index file"
        );
        let hash: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(text.as_bytes()).into();
        assert!(
            !files_with_bytes(&index_dir, &hash).is_empty(),
            "{tag}'s vector isn't kept"
        );
        carol_vectors.push((tag, hash, vector));
    }
    // Her turns are in their index too, which goes with her.
    sync_turns().await;
    assert!(!turn_files("xqcarolran").is_empty());
    // Home as the server keeps it for alice (who was active in acme, Carol among them), bob (the sources he may read,
    // hers among them) and globex's erin.
    let people = kept_home(s, "?org=acme", &alice, "/activity/people").await;
    let bob_reads = kept_home(s, "?org=acme", &bob, "/counts/sources").await;
    let erins = kept_home(s, "?org=globex", &erin, "/counts/sources").await;
    // Acme's admin forgets Carol.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "forget_user", "user": "Carol@acme.com", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        write_late.lock().unwrap().is_none(),
        "the forget made no commit after it swept a1's readers"
    );
    // An index update since may have left vectors again, of what stays: none that was there with hers.
    for f in &her_hot {
        assert!(!f.exists(), "{} outlived the forget", f.display());
    }
    // She is in neither scope's readers any more; Bob still is in acme's.
    assert_eq!(
        readers_with("carol@acme.com"),
        Vec::<PathBuf>::new(),
        "she is still written down as a recent Home reader"
    );
    assert!(
        !readers_with("bob@acme.com").is_empty(),
        "the forget took Bob's reads too"
    );
    // The Homes kept for alice and bob are never answered again: neither counts her right after. Globex's is as it was.
    for (who, at, before) in [
        (&alice, "/activity/people", people),
        (&bob, "/counts/sources", bob_reads),
    ] {
        let h = home_of(s, "?org=acme", who).await.unwrap();
        assert!(
            h.pointer(at)
                .and_then(Value::as_u64)
                .is_none_or(|n| n < before),
            "Home's {at} still {before} right after the forget: {h}"
        );
        assert!(kept_home(s, "?org=acme", who, at).await < before);
    }
    assert_eq!(
        kept_home(s, "?org=globex", &erin, "/counts/sources").await,
        erins
    );
    // What was kept of her activity and of the advice page is never answered again: none of hers right after.
    let (status, text) = admin_as(s, &alice, activity.clone()).await;
    assert_eq!(status, 200, "{text}");
    assert!(
        !text.contains("xqcarolasked") && !text.to_lowercase().contains("carol@acme.com"),
        "her activity read right after the forget: {text}"
    );
    let (status, text) = admin_as(s, &alice, listed.clone()).await;
    assert_eq!(status, 200, "{text}");
    assert!(
        !text.contains("xqcarolasked") && !text.to_lowercase().contains("carol@acme.com"),
        "her activity listed (light) right after the forget: {text}"
    );
    let (status, text) = post(&format!("{s}/browse?org=acme"), &alice, &usage).await;
    assert_eq!(status, 200, "{text}");
    assert!(
        !text.contains("xqcarolasked") && !text.to_lowercase().contains("carol@acme.com"),
        "her sessions on the advice page right after the forget: {text}"
    );
    let (status, text) = post(&format!("{s}/browse?org=acme"), &alice, &by_person).await;
    assert_eq!(status, 200, "{text}");
    assert!(
        !text.to_lowercase().contains("carol@acme.com")
            && !text.contains("xqcarolskill")
            && text.contains("xqbobskill"),
        "her usage by person right after the forget: {text}"
    );
    // Nor is the list of traces kept for alice: Carol's trace went with her, Bob's stays.
    let (status, text) = post(&format!("{s}/browse?org=acme"), &alice, &otel).await;
    assert_eq!(status, 200, "{text}");
    assert!(
        !text.contains("xqspancarols"),
        "her trace listed right after the forget: {text}"
    );
    assert!(text.contains("chat xqspanbobkeeps"), "{text}");
    // What was kept of them for bob is never answered again: none of hers is listed now.
    let (status, text) = post(&format!("{s}/browse?org=acme"), &bob, &ls).await;
    assert!(status == 200 || status == 404, "{text}");
    for t in &carol_tags {
        assert!(
            !text.contains(t),
            "{t} listed for bob right after the forget: {text}"
        );
    }
    // Nothing of the traces her own keys sent is left, by the key she revoked before either; Bob's, and what the org's
    // key sent, stay.
    for t in ["xqownlaptop", "xqownold"] {
        assert_eq!(in_files(t), Vec::<PathBuf>::new(), "{t} is left");
    }
    for t in ["xqownbobs", "xqorgsent"] {
        assert!(!in_files(t).is_empty(), "{t} went with her");
    }
    assert!(trace_of(&bob, &"d3".repeat(16)).await.contains("xqownbobs"));
    let done: Value = serde_json::from_str(&body).unwrap();
    // Her eight notes with the records of what she was served before the last four, both parts of her advice trace,
    // her session transcript's three versions of two parts (the two she forgot too), the part she wrote and forgot
    // of the session whose spans name Bob too, her session's conversation so far, the two kept of the session that
    // searched her turns, the two versions of the messages she appended to one, and the two parts of the conversation
    // her hook's Stops sent (0 to 2, which she forgot, and 2 to 4). Of what was deleted by its source: three parts of
    // another session's conversation (0 to 2 and 2 to 4, deleted, and 4 to 6, sent after) and two of its transcript
    // (0 to 4, deleted, and 4 to 9, sent after). And the two sessions' traces her own keys sent.
    assert_eq!(done["forgotten"]["acme"]["episodes"], 32, "{body}");
    // Her facts: nine extracted (the one she forgot and one Bob's words support too among them), a1's lens fact drawn
    // from her note, and her eight notes' own (each note is a fact citing it alone). The sentences she forgot go with
    // them: the fact's, and the one she forgot before any fact was drawn from it.
    assert_eq!(done["forgotten"]["acme"]["facts"], 18, "{body}");
    assert_eq!(done["forgotten"]["acme"]["quotes"], 2, "{body}");
    // Her ownership, her decision and the proposal built on her note are in no file; the entity is unowned, the
    // inbox doesn't list the proposal, and a change to the entity publishes without review.
    for t in [
        "xqgovsource",
        "xqgovvalue",
        "xqgovnote",
        "xqcarolprefix",
        "xqcarolnextturn",
        "xqcarolran",
        "xqcarolsaw",
        "xqcarolmore",
        "xqcarolappended",
        "xqcarolunsaid",
    ] {
        assert_eq!(in_files(t), Vec::<PathBuf>::new(), "{t} still stored");
    }
    let (status, body) = admin_as(s, &alice, export.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        !body.contains("carol@acme.com") && body.contains("xqbobtrace"),
        "her advice traces outlived her, or took Bob's with them: {body}"
    );
    let (status, body) = admin_as(s, &alice, json!({"op": "entity_owners", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("deal:xqgov"), "{body}");
    let (status, body) = admin_as(s, &bob, json!({"op": "list_proposals", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        !body.contains(&gov_proposal) && !body.contains("xqgov"),
        "{body}"
    );
    let free = Episode::new("note:owner", b"xqgovfree owner note", &["group:acme.all"]);
    let free_fact = Fact::new("deal:xqgov", "owner", "xqgovfree").from_episodes(&[&free]);
    store
        .commit(&acme, "test", &[free], &[free_fact])
        .await
        .unwrap();
    // Her activity is gone from what her admins read, her conversation too.
    let (status, body) = admin_as(s, &alice, conversation.clone()).await;
    assert_eq!(status, 403, "{body}");
    assert!(!body.contains("xqcarolasked"), "{body}");
    let (status, body) = admin_as(s, &alice, activity.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        !body.contains("xqcarolasked") && !body.to_lowercase().contains("carol@acme.com"),
        "{body}"
    );
    let (status, body) = admin_as(s, &alice, user_facts.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("xqmixedfact"), "{body}");
    // Gone from her session's branch too.
    until(
        s,
        &on_branch,
        &alice,
        &[&branch_note],
        "her session's branch after forget",
        |r| {
            r.as_ref()
                .is_some_and(|r| !r.contains("xqcarolbranch") && r.contains("xqbobkeeps"))
        },
    )
    .await;
    // Gone from every read path, for everyone; the rest of acme's memory stays.
    until(s, "?org=acme", &bob, &acme_ids, "acme after forget", |r| {
        r.as_ref().is_some_and(|r| {
            carol_tags.iter().all(|t| !r.contains(t))
                && ["xqorgalpha", "xqbobkeeps", "xqbobfact"]
                    .iter()
                    .all(|t| r.contains(t))
        })
    })
    .await;
    until(
        s,
        "?org=acme",
        &alice,
        &acme_ids,
        "alice, acme after forget",
        |r| {
            r.as_ref().is_some_and(|r| {
                carol_tags.iter().all(|t| !r.contains(t)) && r.contains("xqbobkeeps")
            })
        },
    )
    .await;
    // Through Bob's pin, taken before the forget, Carol's memory is gone too; the rest of what it holds stays.
    until(
        s,
        &bob_pinned,
        &bob,
        &acme_ids,
        "bob's pin after forget",
        |r| {
            r.as_ref().is_some_and(|r| {
                carol_tags.iter().all(|t| !r.contains(t))
                    && ["xqorgalpha", "xqbobkeeps"].iter().all(|t| r.contains(t))
            })
        },
    )
    .await;
    // Carol no longer belongs to acme or its team.
    until(
        s,
        "?org=acme&team=a1",
        &carol,
        &a1_ids,
        "carol refused",
        |r| r.is_none(),
    )
    .await;
    // Dan joins a1 to check the team's memory: Carol's note and the fact from it are gone, the rest stays.
    admin(
        s,
        json!({"op": "add_to_team", "org": "acme", "team": "a1", "users": ["dan@acme.com"]}),
    )
    .await;
    let dan = id_token(&issuer, "dan@acme.com");
    until(
        s,
        "?org=acme&team=a1",
        &dan,
        &a1_ids,
        "a1 after forget",
        |r| {
            r.as_ref().is_some_and(|r| {
                carol_tags.iter().all(|t| !r.contains(t)) && r.contains("xqteamalpha")
            })
        },
    )
    .await;
    // Nor through her own pin of a1, read by Dan.
    until(
        s,
        &format!("?org=acme&team=a1&at={carol_pin}"),
        &dan,
        &a1_ids,
        "a1 through carol's pin after forget",
        |r| {
            r.as_ref().is_some_and(|r| {
                carol_tags.iter().all(|t| !r.contains(t)) && r.contains("xqteamalpha")
            })
        },
    )
    .await;
    // And from every file: tables, old snapshots, bodies, the search index. Her held session row too: the flush
    // after the forget doesn't bring it back. The two live pins keep none of it.
    memstore::sessions::flush().await.unwrap();
    for t in carol_tags.iter().chain(&[
        "xqcarolsession",
        "xqcarolconvo",
        "xqcarolheldconvo",
        "xqcarolpartgone",
        "xqcarolpartafter",
        "xqcarolsrcone",
        "xqcarolsrctwo",
        "xqcarolsrcthree",
        "xqcarolsrcran",
        "xqcarolsrcnext",
        "xqcarollonger",
        "xqscriptmixed",
        "xqscriptcarols",
        "xqcallcarols",
        "xqspancarols",
        "xqfbcarolstrace",
        "xqfbcarolgave",
        "xqlistcarolsset",
        "xqlistcarolstrace",
        "xqlistcaroladded",
        "xqlistincarols",
        "xqscorecarols",
        "xqmoncarols",
        "xqrulecarolsdel",
        "xqrulecarolsrep",
        "xqrulebobsdel",
        "xqrulebobsrep",
    ]) {
        assert!(
            in_files(t).is_empty(),
            "{t} still stored: {:?}",
            in_files(t)
        );
    }
    // The rule she deleted stays deleted, and the one she replaced isn't Bob's again: neither stands (read afresh,
    // past this store's cache of the table).
    let after = rules_now(&Store::new(catalog.clone()), &acme).await;
    assert!(
        after.contains(&"xqmonbobkeeps".to_string())
            && !after.contains(&"xqmondeleted".to_string())
            && !after.contains(&"xqmonreplaced".to_string()),
        "{after:?}"
    );
    // Nor does any index file hold her facts' vectors or their texts' hashes: not the vectors kept of acme's and
    // a1's facts for their indexes' next build either.
    for (tag, hash, vector) in &carol_vectors {
        assert_eq!(
            files_with_bytes(&index_dir, vector),
            Vec::<PathBuf>::new(),
            "{tag}'s vector still stored"
        );
        assert_eq!(
            files_with_bytes(&index_dir, hash),
            Vec::<PathBuf>::new(),
            "{tag}'s text hash still stored"
        );
    }
    for t in acme_tags.iter().chain(&globex_tags).chain(&[
        "xqscriptbobkeeps",
        "xqcallbobkeeps",
        "xqspanbobkeeps",
        "xqfbbobkeeps",
        "xqlistbobsset",
        "xqlistbobkeeps",
        "xqscorebobkeeps",
        "xqmonbobkeeps",
    ]) {
        assert!(!in_files(t).is_empty(), "{t} lost by forgetting carol");
    }
    assert_eq!(
        store
            .scripts(&acme, "")
            .await
            .unwrap()
            .iter()
            .map(|r| r.script_id.as_str())
            .collect::<Vec<_>>(),
        ["xqscriptbobkeeps"],
        "the team's scripts after forgetting carol"
    );
    // The fact her note backed is gone with it, and Bob's own and the org's stay. The feedback she gave is gone too
    // (her flag on Bob's fact, the check's flag in her session), and so is Bob's vote on the fact her note backed;
    // his vote on the org's fact stays. A fact's tally is served only on a search's graph rows, which these facts
    // never are (a search answers with the notes they cite), so the votes are checked where they are kept.
    let t = Instant::now();
    loop {
        let h = hits(
            s,
            "?org=acme",
            &bob,
            "owner deal xqbobfact xqorgalpha xqmixedfact",
        )
        .await;
        let kept = h.contains_key("xqbobfact")
            && h.contains_key("xqorgalpha")
            && !h.contains_key("xqmixedfact");
        if kept {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "facts after the forget: {h:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    for t in ["xqcarolvoted", "xqcarolflagged", "xqbobvotedmixed"] {
        assert_eq!(in_files(t), Vec::<PathBuf>::new(), "{t} still stored");
    }
    assert!(
        !in_files("xqbobvotedkeeps").is_empty(),
        "bob's vote lost by forgetting carol"
    );
    // Globex reads as before.
    until(
        s,
        "?org=globex",
        &erin,
        &b_ids,
        "globex after forget",
        |r| {
            r.as_ref()
                .is_some_and(|r| r.contains("xqorgbeta") && r.contains("xqerinbeta"))
        },
    )
    .await;
    // The tombstone: in acme's audit, who forgot whom, with counts and no content.
    let audit = admin(
        s,
        json!({"op": "audit", "org": "acme", "kind": "change", "since_secs": 3600}),
    )
    .await;
    let tomb = audit["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| {
            e["detail"]
                .as_str()
                .unwrap_or("")
                .starts_with("forget carol@acme.com in acme")
        })
        .unwrap_or_else(|| panic!("no tombstone: {audit}"));
    assert_eq!(tomb["actor"], "alice@acme.com", "{tomb}");
    assert!(!audit.to_string().contains("xq"), "{audit}");

    // Reads are audited: acme's key and acme's people read acme above, each read a row naming the caller,
    // the memory and the episodes that came back, in acme's audit only and with none of their text.
    let reads_of = |org: &'static str| {
        let (s, a) = (s.to_string(), org);
        async move {
            admin(
                &s,
                json!({"op": "audit", "org": a, "kind": "read", "since_secs": 3600}),
            )
            .await
        }
    };
    let acme_reads = reads_of("acme").await;
    let rows = acme_reads["events"].as_array().unwrap();
    let key_read = rows
        .iter()
        .find(|e| e["actor"] == "key:acme/dash" && e["scope"] == "org:acme")
        .unwrap_or_else(|| panic!("no read row for acme's key: {acme_reads}"));
    assert!(
        key_read["episodes"]
            .as_array()
            .is_some_and(|e| !e.is_empty()),
        "{key_read}"
    );
    assert!(
        rows.iter().any(|e| e["actor"] == "bob@acme.com"),
        "bob's read: {acme_reads}"
    );
    assert!(!acme_reads.to_string().contains("xq"), "{acme_reads}");
    let globex_reads = reads_of("globex").await;
    assert!(
        !globex_reads.to_string().contains("acme"),
        "acme's reads in globex's audit: {globex_reads}"
    );
    // A caller who must be refused leaves no read row: carol, forgotten above, reads nothing of acme's.
    let (status, _) = admin_as(
        s,
        &carol,
        json!({"op": "audit", "org": "acme", "kind": "read"}),
    )
    .await;
    assert_ne!(status, 200, "a member read the audit");
    // The sink got the same events as lines of JSON, once each, and nothing of anyone's text.
    let sunk = std::fs::read_to_string(&sink_file).unwrap();
    assert!(
        sunk.lines().any(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            v["kind"] == "read" && v["actor"] == "key:acme/dash" && v["source"] == "memstore"
        }),
        "no read line in the sink: {sunk}"
    );
    assert!(!sunk.contains("xq"), "{sunk}");

    // A delete that stopped after the directory change: initech is gone from the directory, its memory
    // still stored. Its name can't be taken until the delete is run again, which finishes it.
    admin(
        s,
        json!({"op": "create_org", "org": "initech", "admin": "ida@initech.com"}),
    )
    .await;
    let initech = Scope::org("initech").unwrap();
    let initech_note = seed(&store, &initech, "xqinitech").await;
    // And the turns of a session of its admin's, in the index of them.
    let ida = id_token(&issuer, "ida@initech.com");
    let part = json!({"harness": "claude-code", "repo": "launch", "session_id": "s-xqida", "from": 0,
        "text": "Claude Code session s-xqida in launch: its transcript from entry 0.\n\nUser:\n  xqinitech plan"});
    let (status, body) = post(&format!("{s}/transcripts?org=initech"), &ida, &part).await;
    assert_eq!(status, 200, "{body}");
    store.fresh_visibility(&initech, "main").await.unwrap();
    memstore::turns::sync_now(&store, &initech).await.unwrap();
    assert!(
        files_with(&index_dir, "xqinitech")
            .iter()
            .any(|f| f.to_string_lossy().contains("/turns/")),
        "ida's turns are not in the index"
    );
    let mut halfway = Event {
        at: 0,
        actor: "svc:platform".into(),
        op: "org.delete".into(),
        org: "initech".into(),
        team: None,
        user: None,
        role: None,
        detail: None,
        version: memstore::people::directory::EVENT_VERSION,
    };
    halfway.at = chrono::Utc::now().timestamp_micros();
    store.append_directory(&[halfway]).await.unwrap();
    let (status, body) = admin_as(
        s,
        ADMIN_KEY,
        json!({"op": "create_org", "org": "initech", "admin": "eve@initech.com"}),
    )
    .await;
    assert!(status == 403 && body.contains("isn't purged yet"), "{body}");
    assert!(!in_files("xqinitech").is_empty());
    // An engine from before purging plans as if the name were free: it creates initech again, with an
    // admin of its own. No server serves that org, which would read the old initech's memory.
    let mut ghost_admin =
        Event::new("svc:platform", "member.add", "initech").user("eve@initech.com");
    ghost_admin.role = Some("admin".into());
    store
        .append_directory(&[
            Event::new("svc:platform", "org.create", "initech"),
            ghost_admin,
        ])
        .await
        .unwrap();
    let eve = id_token(&issuer, "eve@initech.com");
    tokio::time::sleep(Duration::from_millis(1500)).await; // past the server's directory staleness
    let got = reads(s, "?org=initech", &eve, &[&initech_note]).await;
    assert!(
        got.is_none(),
        "an org re-created while purging was served: {got:?}"
    );
    let (ok, out, err) = memstore(&home, &["org", "delete", "initech", "--confirm", "initech"]);
    assert!(
        ok && out.contains("purge the memory of org initech"),
        "{out}{err}"
    );
    assert!(
        in_files("xqinitech").is_empty(),
        "{:?}",
        in_files("xqinitech")
    );
    // A server whose directory lagged wrote to initech after the purge. Taking the name again purges
    // that first: the new initech starts with nothing of the old one's.
    let lagging = Store::new(catalog.clone());
    let initech = Scope::org("initech").unwrap();
    made_by_an_older_server(&catalog, &initech).await;
    seed(&lagging, &initech, "xqlatewrite").await;
    assert!(!in_files("xqlatewrite").is_empty());
    // Its audit buffer held a sign-in to initech too, flushed now: the delete took initech's rows, and none comes
    // after it.
    let initech_at = store
        .directory_events()
        .await
        .unwrap()
        .iter()
        .filter(|e| e.org == "initech" && e.op == "org.create")
        .map(|e| e.at)
        .max()
        .unwrap();
    lagging
        .append_audit(&[Entry {
            at: chrono::Utc::now().timestamp_micros(),
            kind: Kind::Signin,
            org: Some("initech".into()),
            actor: "xqlateida@initech.com".into(),
            scope: Some("initech".into()),
            path: Some("/search".into()),
            detail: None,
            owner: None,
            status: None,
            count: 1,
            reads: 0,
            writes: 0,
            incarnation: Some(initech_at),
        }])
        .await
        .unwrap();
    assert!(
        !Store::new(catalog.clone())
            .audit_rows()
            .await
            .unwrap()
            .iter()
            .any(|e| e.org.as_deref() == Some("initech")),
        "the deleted initech's rows stored after its delete"
    );
    admin(
        s,
        json!({"op": "create_org", "org": "initech", "admin": "ivy@initech.com"}),
    )
    .await;
    assert!(
        in_files("xqlatewrite").is_empty(),
        "{:?}",
        in_files("xqlatewrite")
    );
    let ivy = id_token(&issuer, "ivy@initech.com");
    until(s, "?org=initech", &ivy, &[], "a new initech", |r| {
        r.as_ref().is_some_and(|r| !r.contains("xqlatewrite"))
    })
    .await;

    // The operator clears initech's memory and keeps initech: ivy still signs in, to an empty memory that takes new
    // writes. Only the operator, only with the org's name repeated; its admin and another org's are refused.
    let cleared = remember(s, "?org=initech", &ivy, "xqclearme the initech owner note").await;
    until(
        s,
        "?org=initech",
        &ivy,
        &[&cleared],
        "initech's note read",
        |r| r.as_ref().is_some_and(|r| r.contains("xqclearme")),
    )
    .await;
    // And a team's, read too: the server holds both scopes' tables when the clear lands, and keeps every other org's
    // after it (`Store::renewed_without_org`), so the org's teams must go with the org.
    for c in [
        json!({"op": "create_team", "org": "initech", "team": "t0"}),
        json!({"op": "add_to_team", "org": "initech", "team": "t0", "users": ["ivy@initech.com"]}),
    ] {
        admin(s, c).await;
    }
    let cleared_team = remember(
        s,
        "?org=initech&team=t0",
        &ivy,
        "xqclearteam the t0 owner note",
    )
    .await;
    until(
        s,
        "?org=initech&team=t0",
        &ivy,
        &[&cleared_team],
        "t0's note read",
        |r| r.as_ref().is_some_and(|r| r.contains("xqclearteam")),
    )
    .await;
    for who in [&ivy, &alice] {
        let (status, body) = admin_as(
            s,
            who,
            json!({"op": "clear_org", "org": "initech", "confirm": "initech"}),
        )
        .await;
        assert_eq!(status, 403, "clear_org by a non-operator: {body}");
    }
    let (status, body) = admin_as(
        s,
        ADMIN_KEY,
        json!({"op": "clear_org", "org": "initech", "confirm": "initch"}),
    )
    .await;
    assert_eq!(status, 400, "clear_org unconfirmed: {body}");
    assert!(
        reads(s, "?org=initech", &ivy, &[&cleared])
            .await
            .is_some_and(|r| r.contains("xqclearme")),
        "a refused clear took initech's memory"
    );
    let done = admin(
        s,
        json!({"op": "clear_org", "org": "initech", "confirm": "initech"}),
    )
    .await;
    assert_eq!(done["cleared"], true, "{done}");
    until(
        s,
        "?org=initech",
        &ivy,
        &[&cleared],
        "initech cleared",
        |r| r.as_ref().is_some_and(|r| !r.contains("xqclearme")),
    )
    .await;
    until(
        s,
        "?org=initech&team=t0",
        &ivy,
        &[&cleared_team],
        "t0 cleared",
        |r| r.as_ref().is_some_and(|r| !r.contains("xqclearteam")),
    )
    .await;
    for t in ["xqclearme", "xqclearteam"] {
        assert!(in_files(t).is_empty(), "{t}: {:?}", in_files(t));
    }
    // A clear done where a session ivy opened before it is still held (another server's buffer, flushed after):
    // what it held is older than the clear, and is not initech's any more.
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "start_session",
        "arguments": {"context": "xqheldsession deploy the initech api"}}});
    let (status, held) = post(&format!("{s}/mcp?org=initech"), &ivy, &call).await;
    assert_eq!(status, 200, "{held}");
    memstore::offboard::clear_org(
        &store,
        &memstore::people::cli::owner(),
        "initech",
        Some("initech"),
    )
    .await
    .done
    .unwrap();
    memstore::sessions::flush().await.unwrap();
    let activity = admin(s, json!({"op": "activity", "org": "initech"})).await;
    assert!(
        !activity.to_string().contains("xqheldsession"),
        "a session from before the clear came back: {activity}"
    );
    assert!(
        in_files("xqheldsession").is_empty(),
        "{:?}",
        in_files("xqheldsession")
    );
    // The server that still has the cleared org's tables asks for the save again, until it reads the directory again.
    let save = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "remember_memory",
        "arguments": {"source": "notes", "body": "xqafterclear a note after the clear", "for": "team"}}});
    let began = Instant::now();
    let again = loop {
        let (_, raw) = post(&format!("{s}/mcp?org=initech"), &ivy, &save).await;
        let v: Value = serde_json::from_str(&raw).unwrap();
        if v["result"]["_meta"]["send_again"] == true && began.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        let t = v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(t.contains("remembered in"), "{raw}");
        let id = t.split("episode ").nth(1).and_then(|t| t.split(',').next());
        break id.unwrap().to_string();
    };
    until(
        s,
        "?org=initech",
        &ivy,
        &[&again],
        "a write after the clear",
        |r| r.as_ref().is_some_and(|r| r.contains("xqafterclear")),
    )
    .await;

    // Ivy, initech's admin, deletes its team t1 and all t1 remembered (`purge_team`, the team's name repeated):
    // a plain member and another org's admin are refused, and an unconfirmed purge changes nothing. After it,
    // a session held from before it (flushed once t1 is made again) and t1's note are in no read and no file, and
    // initech's own memory stays.
    for c in [
        json!({"op": "create_team", "org": "initech", "team": "t1"}),
        json!({"op": "add_to_team", "org": "initech", "team": "t1", "users": ["ike@initech.com"]}),
    ] {
        admin(s, c).await;
    }
    let ike = id_token(&issuer, "ike@initech.com");
    let gone = remember(
        s,
        "?org=initech&team=t1",
        &ike,
        "xqteamgone the t1 owner note",
    )
    .await;
    until(
        s,
        "?org=initech&team=t1",
        &ike,
        &[&gone],
        "t1's note read",
        |r| r.as_ref().is_some_and(|r| r.contains("xqteamgone")),
    )
    .await;
    // A lens of t1's read ike's note in initech: its fact lives in initech, tagged for t1 (`Store::commit_lens_extracted`).
    let initech = Scope::org("initech").unwrap();
    let ike_org = remember(s, "?org=initech", &ike, "xqikeorg owner note").await;
    let mut lensed = Fact::new("deal:xqteamlens", "owner", "xqteamlens");
    lensed.source_episodes = [ike_org.as_str().into()].into();
    lensed.tags = lensed
        .tags
        .iter()
        .cloned()
        .chain(["lens-t1".into()])
        .collect();
    let read = memstore::Extraction {
        episode_id: ike_org.clone(),
        extractor: "lens:t1_notes@v1".into(),
        facts: 1,
        tokens: None,
        usd: None,
    };
    store
        .commit_lens_extracted(&initech, "t1_notes@v1", "test", &[lensed], &[read], None)
        .await
        .unwrap();
    let old_made = memstore::extract::goals::lens::team_made(&store, &initech, "t1")
        .await
        .unwrap();
    assert!(old_made.is_some(), "t1 isn't in the directory");
    let t1_lens = memstore::Principal::new("ike@initech.com", &["t1"]).with_lens("lens-t1");
    let lens_read = async || -> usize {
        store
            .read(&initech, &t1_lens, None)
            .await
            .unwrap()
            .iter()
            .filter(|f| f.is_lens())
            .count()
    };
    assert_eq!(
        lens_read().await,
        1,
        "t1's lens reader didn't read its fact"
    );
    assert!(!in_files("xqteamlens").is_empty());
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "start_session",
        "arguments": {"context": "xqheldteam deploy the t1 api"}}});
    let (status, held) = post(&format!("{s}/mcp?org=initech&team=t1"), &ike, &call).await;
    assert_eq!(status, 200, "{held}");
    let t1 = Scope::team("initech", "t1").unwrap();
    let old_commits: HashSet<String> = store
        .ledger_rows(&t1)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.0)
        .collect();
    assert!(!old_commits.is_empty(), "t1's note committed nothing");
    for who in [&ike, &alice] {
        let (status, body) = admin_as(
            s,
            who,
            json!({"op": "purge_team", "org": "initech", "team": "t1", "confirm": "t1"}),
        )
        .await;
        assert_eq!(
            status, 403,
            "purge_team by someone not initech's admin: {body}"
        );
    }
    let (status, body) = admin_as(
        s,
        &ivy,
        json!({"op": "purge_team", "org": "initech", "team": "t1", "confirm": "initech"}),
    )
    .await;
    assert_eq!(status, 400, "purge_team unconfirmed: {body}");
    assert!(
        reads(s, "?org=initech&team=t1", &ike, &[&gone])
            .await
            .is_some_and(|r| r.contains("xqteamgone")),
        "a refused purge took t1's memory"
    );
    let (status, body) = admin_as(
        s,
        &ivy,
        json!({"op": "purge_team", "org": "initech", "team": "t1", "confirm": "t1"}),
    )
    .await;
    assert_eq!(status, 200, "purge_team by initech's admin: {body}");
    // t1 made again is a new team: ike, back in it, reads nothing of the old one, nor does the session held
    // from before the purge come back when it is flushed now.
    for c in [
        json!({"op": "create_team", "org": "initech", "team": "t1"}),
        json!({"op": "add_to_team", "org": "initech", "team": "t1", "users": ["ike@initech.com"]}),
    ] {
        admin(s, c).await;
    }
    // Its ledger rows wait for the ledger's next compaction, but the t1 made again starts from none of them: no
    // branch, head or owner of the old t1 is its.
    memstore::people::directory::Directory::fresh(&store)
        .await
        .unwrap();
    let carried: Vec<String> = store
        .ledger_rows(&t1)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.0)
        .filter(|c| old_commits.contains(c))
        .collect();
    assert_eq!(
        carried,
        Vec::<String>::new(),
        "t1 made again reads the old t1's ledger"
    );
    memstore::sessions::flush().await.unwrap();
    until(
        s,
        "?org=initech&team=t1",
        &ike,
        &[&gone],
        "t1 made again",
        |r| {
            r.as_ref()
                .is_some_and(|r| !r.contains("xqteamgone") && !r.contains("xqheldteam"))
        },
    )
    .await;
    for t in ["xqteamgone", "xqheldteam"] {
        assert!(in_files(t).is_empty(), "{t}: {:?}", in_files(t));
    }
    // The old t1's lens fact went with it: the t1 made again, whose lens tag is the same, reads none of it, and
    // the org's next purge takes it out of every file, ike's own note staying.
    let t0 = Instant::now();
    while lens_read().await != 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "t1 made again reads the old t1's lens fact"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // A lens run of the old t1's, still reading when its team was purged, writes after: what it wrote goes once the
    // run finds its team is no longer the one it started for, and a team the org doesn't have is read for by none.
    let settle = memstore::extract::goals::lens::settle;
    let mut late = Fact::new("deal:xqteamlate", "owner", "xqteamlate");
    late.source_episodes = [ike_org.as_str().into()].into();
    late.tags = late
        .tags
        .iter()
        .cloned()
        .chain(["lens-t1".into()])
        .collect();
    let read = memstore::Extraction {
        episode_id: ike_org.clone(),
        extractor: "lens:t1_calls@v1".into(),
        facts: 1,
        tokens: None,
        usd: None,
    };
    store
        .commit_lens_extracted(&initech, "t1_calls@v1", "test", &[late], &[read], None)
        .await
        .unwrap();
    let made_now = memstore::extract::goals::lens::team_made(&store, &initech, "t1")
        .await
        .unwrap();
    assert!(
        made_now.is_some() && made_now != old_made,
        "t1 made again: {made_now:?}"
    );
    assert_eq!(settle(&store, &initech, "t1", made_now).await.unwrap(), 0);
    assert_eq!(lens_read().await, 1, "the late lens fact wasn't written");
    assert_eq!(settle(&store, &initech, "t1", old_made).await.unwrap(), 1);
    assert_eq!(
        lens_read().await,
        0,
        "t1 made again reads what the old t1's lens wrote after the purge"
    );
    let no_team = memstore::extract::goals::lens::team_made(&store, &initech, "t9")
        .await
        .unwrap();
    assert_eq!(no_team, None);
    let (ok, out, err) = memstore(&home, &["org", "purge", "initech"]);
    assert!(ok, "{out}{err}");
    for t in ["xqteamlens", "xqteamlate"] {
        assert!(in_files(t).is_empty(), "{t}: {:?}", in_files(t));
    }
    assert!(
        in_files("xqteamlens").is_empty(),
        "{:?}",
        in_files("xqteamlens")
    );
    assert!(
        !in_files("xqikeorg").is_empty(),
        "the purge took ike's note"
    );
    // The new t1 remembers from here, and keeps it through the ledger's compaction below.
    let kept = remember(s, "?org=initech&team=t1", &ike, "xqteamnew the new t1 note").await;
    until(
        s,
        "?org=initech&team=t1",
        &ike,
        &[&kept],
        "the new t1's note read",
        |r| r.as_ref().is_some_and(|r| r.contains("xqteamnew")),
    )
    .await;
    // t2 is purged, and a server that lags the purge writes to it after: made again, t2 has none of that. It then
    // remembers a note and is deleted keeping its memory, which stays its own: through the ledger's compaction, and
    // when t2 is made again, as only a purge ends it.
    let made_t2 = [
        json!({"op": "create_team", "org": "initech", "team": "t2"}),
        json!({"op": "add_to_team", "org": "initech", "team": "t2", "users": ["ike@initech.com"]}),
    ];
    for c in &made_t2 {
        admin(s, c.clone()).await;
    }
    admin(
        s,
        json!({"op": "purge_team", "org": "initech", "team": "t2", "confirm": "t2"}),
    )
    .await;
    let t2 = Scope::team("initech", "t2").unwrap();
    let late = Episode::new("notes", b"xqteamlag the old t2 note", &["*"]);
    let lagging = Store::new(catalog.clone());
    made_by_an_older_server(&catalog, &t2).await;
    lagging.commit(&t2, "test", &[late], &[]).await.unwrap();
    assert!(!in_files("xqteamlag").is_empty());
    for c in &made_t2 {
        admin(s, c.clone()).await;
    }
    assert_eq!(
        in_files("xqteamlag"),
        Vec::<PathBuf>::new(),
        "t2 made again holds what was written after its purge"
    );
    let stays = remember(s, "?org=initech&team=t2", &ike, "xqteamstays the t2 note").await;
    // By the directory as it is now: which rows are t2's goes by when it was made.
    let t2_commits = async || -> HashSet<String> {
        Directory::fresh(&store).await.unwrap();
        let rows = store.ledger_rows(&t2).await.unwrap();
        rows.into_iter().map(|r| r.0).collect()
    };
    let before = t2_commits().await;
    assert!(!before.is_empty(), "t2's note committed nothing");
    admin(
        s,
        json!({"op": "delete_team", "org": "initech", "team": "t2"}),
    )
    .await;
    store
        .compact_ledger(&memstore::offboard::quiet)
        .await
        .unwrap();
    for c in &made_t2 {
        admin(s, c.clone()).await;
    }
    assert!(
        t2_commits().await.is_superset(&before),
        "t2 deleted keeping its memory lost its ledger rows"
    );
    until(
        s,
        "?org=initech&team=t2",
        &ike,
        &[&stays],
        "t2 made again after a delete that kept its memory",
        |r| r.as_ref().is_some_and(|r| r.contains("xqteamstays")),
    )
    .await;
    assert!(
        reads(s, "?org=initech", &ivy, &[&again])
            .await
            .is_some_and(|r| r.contains("xqafterclear")),
        "purging t1 took initech's own memory"
    );

    // Acme's admin writes the org's context and its team a1's, and the directory is snapshotted: the text is in the
    // directory's log (every change of it is) and in the snapshot's state until acme is deleted.
    let context_tags = ["xqacmecontext", "xqteamcontext"];
    for (team, tag) in [(None, context_tags[0]), (Some("a1"), context_tags[1])] {
        let (code, body) = admin_as(
            s,
            &alice,
            json!({"op": "set_settings", "org": "acme", "team": team,
                   "settings": {"context": format!("# Acme\n\nA release ships once {tag} passes.\n")}}),
        )
        .await;
        assert_eq!(code, 200, "{body}");
    }
    admin(s, json!({"op": "snapshot"})).await;
    for t in context_tags {
        assert!(!in_files(t).is_empty(), "{t} should be in the warehouse");
    }
    // Acme is deleted by the operator: only with its name repeated. Its commits are in the ledger until then.
    assert!(
        !ledger_with("memory_org_acme").is_empty(),
        "no ledger file names acme's scope before the delete"
    );
    let (ok, _, err) = memstore(&home, &["org", "delete", "acme"]);
    assert!(!ok && err.contains("--confirm acme"), "{err}");
    let (ok, _, err) = memstore(&home, &["org", "delete", "acme", "--confirm", "acmee"]);
    assert!(!ok && err.contains("--confirm acme"), "{err}");
    // Local copies of acme's index vectors, of every part of its index (brought up to date first: the forget above
    // dropped it), as a rerank keeps them (a directory per part naming it), and of a part elsewhere that stays.
    let copy = |name: &str, uri: &Path| -> PathBuf {
        let d = vectors_dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("uri"), uri.display().to_string()).unwrap();
        std::fs::write(d.join("0-0000000000000000.f16"), [0u8; 8]).unwrap();
        d
    };
    index(&store, &[acme.clone(), a1.clone()]).await;
    let acme_parts: Vec<PathBuf> = std::fs::read_dir(index_dir.join("memory_org_acme"))
        .unwrap()
        .flatten()
        .filter_map(|layout| std::fs::read_dir(layout.path()).ok())
        .flat_map(|parts| parts.flatten().map(|p| p.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "lance"))
        .collect();
    assert!(
        acme_parts.len() > 1,
        "acme's index has no parts: {acme_parts:?}"
    );
    let hot_dir = hot("memory_org_acme")
        .first()
        .expect("acme has no hot vectors")
        .parent()
        .unwrap()
        .to_path_buf();
    let acme_copies: Vec<PathBuf> = acme_parts
        .iter()
        .enumerate()
        .map(|(i, p)| copy(&format!("acme{i}"), p))
        .collect();
    let other_copy = copy("elsewhere", &warehouse);
    // A session of Bob's running in acme as acme is deleted, by another process, which Alice's agent is told of as she
    // starts on the same work (`memstore::same_work`): no acme of its name tells of it after.
    let start = |bearer: &str, context: &str| {
        let (bearer, context) = (bearer.to_string(), context.to_string());
        async move {
            let args = json!({"harness": "claude-code", "repo": "docs", "context": context});
            let (_, raw) =
                crate::isolation::mcp_call(s, "?org=acme", &bearer, "start_session", args).await;
            serde_json::from_str::<Value>(&crate::isolation::tool_text(&raw).0)
                .unwrap_or_else(|e| panic!("no start: {e}: {raw}"))
        }
    };
    start(&bob, "xqsamework tidy the docs DOC-7").await;
    let t = Instant::now();
    loop {
        let v = start(&alice, "the docs DOC-7 need tidying").await;
        if v["working_now"].to_string().contains("bob@acme.com") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "alice was never told of bob's session: {v}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Home kept for its people as it is deleted.
    kept_home(s, "?org=acme", &alice, "/counts/sources").await;
    kept_home(s, "?org=acme", &bob, "/counts/sources").await;
    kept_home(s, "?org=acme&team=a1", &dan, "/counts/sources").await;
    let (ok, out, err) = memstore(&home, &["org", "delete", "acme", "--confirm", "acme"]);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains("delete org acme") && out.contains("purge the memory of org acme"),
        "{out}"
    );
    for d in &acme_copies {
        assert!(!d.exists(), "{} outlived acme's delete", d.display());
    }
    assert_eq!(
        hot("memory_org_acme"),
        Vec::<PathBuf>::new(),
        "hot vectors outlived acme's delete"
    );
    // One a server still behind the delete wrote just after it goes with the next sweep past its time, though no
    // index update goes over acme again.
    std::fs::create_dir_all(&hot_dir).unwrap();
    std::fs::write(hot_dir.join("late.vec"), b"late").unwrap();
    assert_eq!(
        memstore::search::hot::sweep_older(&store, Duration::from_secs(1200))
            .await
            .unwrap(),
        0,
        "a sweep took vectors still in their time"
    );
    memstore::search::hot::sweep_older(&store, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        hot("memory_org_acme"),
        Vec::<PathBuf>::new(),
        "late hot vectors outlived the sweep"
    );
    assert!(
        other_copy.join("uri").exists(),
        "a copy of no part of acme's went with it"
    );
    // The delete is of a version an engine from before purging doesn't read: it stops there, so it can't
    // plan acme again (as if the name were free) while acme's memory is purged.
    let deletes: Vec<i64> = store
        .directory_events()
        .await
        .unwrap()
        .iter()
        .filter(|e| e.org == "acme" && e.op == "org.delete")
        .map(|e| e.version)
        .collect();
    assert_eq!(
        deletes,
        vec![memstore::people::directory::PURGE_VERSION],
        "an engine from before purging would read the delete"
    );
    const { assert!(memstore::people::directory::PURGE_VERSION > 1) };
    // Its key and its people are refused; nothing of it is readable.
    for (who, sel) in [
        (&a_key, ""),
        (&a_key, "?org=acme"),
        (&alice, "?org=acme"),
        (&bob, "?org=acme"),
        (&dan, "?org=acme&team=a1"),
    ] {
        until(s, sel, who, &acme_ids, "refused after delete", |r| {
            r.is_none()
        })
        .await;
    }
    // Nor is the Home kept for each of them, globex's still answered.
    for (who, sel) in [
        (&alice, "?org=acme"),
        (&bob, "?org=acme"),
        (&dan, "?org=acme&team=a1"),
    ] {
        let h = home_of(s, sel, who).await;
        assert!(h.is_err(), "Home answered after acme's delete: {h:?}");
    }
    kept_home(s, "?org=globex", &erin, "/counts/sources").await;
    // Its tags are in no file under the warehouse or the index.
    for t in acme_tags.iter().chain(&carol_tags).chain(&context_tags) {
        assert!(
            in_files(t).is_empty(),
            "{t} still stored: {:?}",
            in_files(t)
        );
    }
    // With acme's settings changes gone from the log and the snapshots taken before replaced, the newest snapshot
    // is the one taken after them, and what the log folds to.
    let check = admin(s, json!({"op": "check_directory"})).await;
    assert_eq!(check["agrees"], true, "{check}");
    assert!(
        check["check"]["snapshot"].is_array(),
        "no snapshot: {check}"
    );
    // Nobody is written down as a recent reader of its Home any more.
    assert_eq!(readers_with("bob@acme.com"), Vec::<PathBuf>::new());
    // Its rows are gone from the audit and key usage tables (read with a fresh store, no cache).
    let fresh = Store::new(catalog.clone());
    assert!(
        !fresh.key_usage().await.unwrap().contains_key(&a_key_sha),
        "acme's key usage kept"
    );
    let rows = fresh.audit_rows().await.unwrap();
    assert!(
        !rows.iter().any(|e| e.org.as_deref() == Some("acme")),
        "acme's audit rows kept"
    );
    // The delete itself is in the audit, under no org.
    assert!(
        rows.iter().any(|e| e.org.is_none()
            && e.detail
                .as_deref()
                .is_some_and(|d| d.starts_with("delete org acme"))),
        "no audit row for the delete"
    );
    // Globex is untouched: its people and key read all of it, its files are all there.
    until(
        s,
        "?org=globex",
        &erin,
        &b_ids,
        "globex after delete",
        |r| {
            r.as_ref()
                .is_some_and(|r| r.contains("xqorgbeta") && r.contains("xqerinbeta"))
        },
    )
    .await;
    until(s, "", &b_key, &b_ids, "globex's key after delete", |r| {
        r.as_ref().is_some_and(|r| r.contains("xqorgbeta"))
    })
    .await;
    for t in &globex_tags {
        assert!(!in_files(t).is_empty(), "{t} lost deleting acme");
    }
    // The window compacts the ledger again after the delete (globex's commits since give it files to merge), and
    // brings none of acme's rows back: no ledger file, live or left over, names its scopes.
    let deleted_at = chrono::Utc::now().timestamp_micros();
    for t in ["xqafterdel1", "xqafterdel2", "xqafterdel3"] {
        seed(&store, &Scope::org("globex").unwrap(), t).await;
    }
    let up = Instant::now();
    while !Store::new(catalog.clone())
        .audit_rows()
        .await
        .unwrap()
        .iter()
        .any(|e| {
            e.kind == Kind::Maintenance
                && e.at >= deleted_at
                && e.org.is_none()
                && e.detail
                    .as_deref()
                    .is_some_and(|d| d.starts_with("ledger_compaction ok"))
        })
    {
        assert!(
            up.elapsed() < Duration::from_secs(60),
            "the server never compacted the ledger after the delete"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(ledger_with("memory_org_acme"), Vec::<PathBuf>::new());
    assert!(!ledger_with("memory_org_globex").is_empty());
    // The same compaction took the old t1's ledger rows and kept the new t1's: its note is read still.
    for c in &old_commits {
        assert_eq!(ledger_with(c), Vec::<PathBuf>::new(), "the old t1's {c}");
    }
    assert!(
        !ledger_with("memory_org_initech__team_t1").is_empty(),
        "the compaction took the new t1's commits with the old t1's"
    );
    until(
        s,
        "?org=initech&team=t1",
        &ike,
        &[&kept],
        "the new t1 after the compaction",
        |r| r.as_ref().is_some_and(|r| r.contains("xqteamnew")),
    )
    .await;
    // The name is free again, and a new acme reads nothing of the old one.
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "zed@acme.com"}),
    )
    .await;
    let zed = id_token(&issuer, "zed@acme.com");
    until(s, "?org=acme", &zed, &acme_ids, "a new acme", |r| {
        r.as_ref()
            .is_some_and(|r| acme_tags.iter().chain(&carol_tags).all(|t| !r.contains(t)))
    })
    .await;
    // Nor is its agent told of the old acme's sessions.
    let v = start(&zed, "the docs DOC-7 need tidying").await;
    assert!(
        v["working_now"].is_null() && !v.to_string().contains("bob@acme.com"),
        "the old acme's session told in the new acme: {v}"
    );
    // A server whose directory still held the old acme flushes what it recorded for it after the purge
    // and the new acme's creation: a sign-in, a refusal, a key's use and a person's, all this hour.
    let old_acme = store
        .directory_events()
        .await
        .unwrap()
        .iter()
        .filter(|e| e.org == "acme" && e.op == "org.create")
        .map(|e| e.at)
        .min()
        .unwrap();
    let now = chrono::Utc::now().timestamp_micros();
    let late = |kind: Kind, actor: &str| Entry {
        at: now,
        kind,
        org: Some("acme".into()),
        actor: actor.into(),
        scope: Some("acme".into()),
        path: Some("/search".into()),
        detail: None,
        owner: None,
        status: None,
        count: 1,
        reads: 1,
        writes: 0,
        incarnation: Some(old_acme),
    };
    let mut key_row = late(Kind::Key, "key:acme/dash");
    key_row.at = now.div_euclid(3_600_000_000) * 3_600_000_000;
    let mut use_row = late(Kind::Use, "alice@acme.com");
    use_row.at = key_row.at;
    lagging
        .append_audit(&[
            late(Kind::Signin, "alice@acme.com"),
            late(Kind::Refusal, "bob@acme.com"),
            key_row,
            use_row,
        ])
        .await
        .unwrap();
    lagging
        .append_key_usage(&[(a_key_sha.clone(), "acme".into(), "dash".into(), now)])
        .await
        .unwrap();
    // None of it is stored: the old acme's delete removed its rows, and a server that hears of the delete late
    // writes it no more of them, nor its key's uses.
    let fresh = Store::new(catalog.clone());
    let stored: Vec<Entry> = fresh
        .audit_rows()
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.org.as_deref() == Some("acme") && e.incarnation == Some(old_acme))
        .collect();
    assert!(
        stored.is_empty(),
        "the deleted acme's rows stored after its delete: {stored:?}"
    );
    assert!(
        !fresh.key_usage().await.unwrap().contains_key(&a_key_sha),
        "the deleted acme's key's use stored after its delete"
    );
    // A stray `org.create` in the log (no planner writes one for an org that exists; the directory keeps
    // the org as it was): the audit's incarnation is the directory's, the one its rows were stamped with.
    store
        .append_directory(&[Event::new("svc:platform", "org.create", "acme")])
        .await
        .unwrap();
    // Nor its audit: the new acme's admin sees the new org's history only, never who ran the old one,
    // whom it forgot or which keys it had (the directory's log keeps the old org's changes forever),
    // whenever a server wrote it.
    // The new acme's own rows are there: its creation, and zed's sign-in this server recorded for it
    // (the sign-in is recorded beside the request, so it may land a moment after the answer).
    let mut body = String::new();
    let mut signed_in = false;
    for _ in 0..50 {
        let (status, got) = admin_as(
            s,
            &zed,
            json!({"op": "audit", "org": "acme", "since_secs": 86_400}),
        )
        .await;
        assert_eq!(status, 200, "{got}");
        body = got;
        let events: Value = serde_json::from_str(&body).unwrap();
        if events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "signin" && e["actor"] == "zed@acme.com")
        {
            signed_in = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(signed_in, "{body}");
    for old in ["alice@acme.com", "carol@acme.com", "bob@acme.com", "dash"] {
        assert!(
            !body.contains(old),
            "the old acme's {old} in the new one's audit: {body}"
        );
    }
    // And the old acme's admin reads nothing of the new one's.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "audit", "org": "acme", "since_secs": 86_400}),
    )
    .await;
    assert_eq!(status, 403, "{body}");
}

/// Another server's compaction deletes the files it replaced as it lands, which may be at any moment of a delete. After
/// whichever load of the facts, the episodes or the ledger it lands, a purge of what was deleted, a forget of a person and
/// a clear of an org finish, count what they deleted and leave it in no file, and what stays is read as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_another_server_compacts_under_finishes_and_leaves_nothing() {
    if !crate::own_process(
        "offboarding::a_delete_another_server_compacts_under_finishes_and_leaves_nothing",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: this test runs in a process of its own (`own_process`), before any store.
    unsafe { std::env::set_var("AMPUP_MEMORY_INDEX_URI", dir.path().join("index")) };
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let plain = Store::new(catalog.clone());
    let served = Arc::new(DemoteMidForget {
        aside: Default::default(),
        inner: catalog.clone(),
        store: Store::new(catalog),
        armed: Default::default(),
        rewrite: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        made: Default::default(),
        dropped: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        resends: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    });
    let store = Store::new(served.clone());
    let acme = Scope::org("acme").unwrap();
    let initech = Scope::org("initech").unwrap();
    let left = |tag: &str| files_with(dir.path(), tag);
    let kept = seed(&plain, &acme, "xqstays").await;
    let arm = |name, nth| *served.compacts.lock().unwrap() = Some((name, nth));
    // The operation made fewer loads than that: every moment of it was tried.
    let over = || served.compacts.lock().unwrap().take().is_some();

    // The episodes: in the forget below, which rewrites the same tables.
    for name in [memstore::FACTS, memstore::offboard::LEDGER_TABLE] {
        for nth in 1.. {
            let tag = format!("xqpurged{name}{nth}x");
            let source = format!("slack:{name}:{nth}");
            let ep = Episode::new(&source, format!("{tag} owner note").as_bytes(), &["*"]);
            let fact = Fact::new(&format!("deal:{tag}"), "owner", &tag).from_episodes(&[&ep]);
            plain.commit(&acme, "test", &[ep], &[fact]).await.unwrap();
            plain
                .retract_episodes(&acme, "test", &AclTarget::Source(source))
                .await
                .unwrap();
            assert!(!left(&tag).is_empty(), "{tag} should be in the warehouse");
            arm(name, nth);
            let purged = store
                .purge_retracted_in(&acme.namespace())
                .await
                .unwrap_or_else(|e| panic!("{name} compacted after load {nth} of a purge: {e:#}"));
            assert_eq!((purged.episodes, purged.facts), (1, 1), "{tag}: {purged:?}");
            assert!(left(&tag).is_empty(), "{tag} left in {:?}", left(&tag));
            if over() {
                assert!(nth > 1, "a purge never loads {name}");
                break;
            }
        }
    }

    let carol = "carol@acme.com";
    for nth in 1.. {
        let tag = format!("xqforgotten{nth}x");
        let source = format!("mcp:remember_memory:{carol}:notes");
        let ep = Episode::new(&source, format!("{tag} owner note").as_bytes(), &["*"]);
        let fact = Fact::new(&format!("deal:{tag}"), "owner", &tag).from_episodes(&[&ep]);
        plain.commit(&acme, "test", &[ep], &[fact]).await.unwrap();
        arm(memstore::EPISODES, nth);
        let forgotten = store
            .forget_in(&acme.namespace(), carol)
            .await
            .unwrap_or_else(|e| {
                panic!("the episodes compacted after load {nth} of a forget: {e:#}")
            });
        assert_eq!((forgotten.episodes, forgotten.facts), (1, 1), "{tag}");
        assert!(left(&tag).is_empty(), "{tag} left in {:?}", left(&tag));
        if over() {
            assert!(nth > 1, "a forget never loads the episodes");
            break;
        }
    }

    for nth in 1.. {
        let tag = format!("xqcleared{nth}x");
        // With no copy of the tables cleared before: a save on one is refused, to be sent again.
        seed(&Store::new(served.inner.clone()), &initech, &tag).await;
        arm(memstore::offboard::LEDGER_TABLE, nth);
        memstore::offboard::purge_memory(&store, "initech")
            .await
            .unwrap();
        let rows = store
            .forget_ledger("initech")
            .await
            .unwrap_or_else(|e| panic!("the ledger compacted after load {nth} of a clear: {e:#}"));
        assert_eq!(rows, 1, "ledger rows of initech removed");
        for t in [tag, initech.namespace()] {
            assert!(left(&t).is_empty(), "{t} left in {:?}", left(&t));
        }
        if over() {
            assert!(nth > 1, "a clear never loads the ledger");
            break;
        }
    }

    let current = plain.current_episodes(&acme).await.unwrap();
    assert!(current.contains_key(&kept), "acme's own memory is gone");
}

/// What a person forgets leaves their profile (`memstore::profile`, the setting `profile`), and forgetting the person
/// deletes it. Carol tells her agent five things in acme, which folds profiles; then she forgets one of them
/// (`forget_memory`): the profile she is handed and reads holds the other four and nothing of it, and the version
/// folded before, which held it, is read by no one. A record the retired notes dream (`memstore::notes_dream`) wrote
/// of her notes, quoting a session of hers, is read by her until it is retired, and then by no one: she is handed her
/// note as she said it. Then acme's admin forgets Carol:
/// every version of her profile is gone
/// from every file in the warehouse and the index, with her notes and her notes dream's record, and Bob's note
/// stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_note_leaves_its_owners_profile() {
    if !crate::own_process("offboarding::a_forgotten_note_leaves_its_owners_profile") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&warehouse).unwrap();
    let model = crate::isolation::profile_model(String::new(), Default::default()).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_INDEX_URI", &index_dir);
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &model);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_KEEP", "off");
        // The notes that bear on a session's task are picked by their words, never by a decisions model the
        // machine's keys would reach.
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
        // A search may be served what it saw last while the next is built, a minute apart here: a search served
        // past a forget would stay wrong long enough to be seen below.
        std::env::set_var("AMPUP_MEMORY_TEST", "vis_refresh_ms=60000");
    }
    let roots = [warehouse.as_path(), index_dir.as_path()];
    let in_files =
        |tag: &str| -> Vec<PathBuf> { roots.iter().flat_map(|r| files_with(r, tag)).collect() };
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let (listener, port) = bound();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            token_auth: Some(token_auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::get(s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}, {"user": "carol@acme.com"}]}),
        json!({"op": "set_settings", "org": "acme", "settings": {"profile": true}}),
    ] {
        admin(s, change).await;
    }
    let [alice, bob, carol] =
        ["alice@acme.com", "bob@acme.com", "carol@acme.com"].map(|u| id_token(&issuer, u));
    let tool = |bearer: &str, name: &str, args: Value| {
        let (bearer, name) = (bearer.to_string(), name.to_string());
        async move {
            let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": {"name": name, "arguments": args}});
            let (_, raw) = post(&format!("{s}/mcp?org=acme"), &bearer, &call).await;
            let v: Value = serde_json::from_str(&raw).unwrap();
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        }
    };
    // Five notes of Carol's own (the fifth folds her profile), and one of Bob's.
    let tags = [
        "xpfoldzero",
        "xpfoldone",
        "xpfoldtwo",
        "xpfoldthree",
        "xpfoldfour",
    ];
    let mut ids = vec![];
    for t in tags {
        let said = tool(
            &carol,
            "remember_memory",
            json!({"source": "notes", "body": format!("{t} preference: indent with spaces")}),
        )
        .await;
        assert!(said.contains("visible to user:carol@acme.com"), "{said}");
        ids.push(
            said.split("episode ")
                .nth(1)
                .unwrap()
                .split(',')
                .next()
                .unwrap()
                .to_string(),
        );
    }
    let said = tool(
        &bob,
        "remember_memory",
        json!({"source": "notes", "body": "xpbobkeeps owner note"}),
    )
    .await;
    assert!(said.contains("visible to user:bob@acme.com"), "{said}");
    let acme = Scope::org("acme").unwrap();
    let doc = memstore::profile::document("carol@acme.com");
    let carol_reads = memstore::Principal::new("carol@acme.com", &[]);
    // Her profile as she reads it: its newest version's id and body.
    let profile = || async {
        store
            .pin(&acme, memstore::MAIN)
            .await
            .unwrap()
            .document(&store, &carol_reads, &doc, None)
            .await
            .unwrap()
            .map(|(id, _, body)| (id, String::from_utf8(body).unwrap()))
    };
    let t = Instant::now();
    let (folded, body) = loop {
        if let Some(p) = profile().await {
            break p;
        }
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "her profile was never folded"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    for t in tags {
        assert!(body.contains(t), "{t} not in her profile: {body}");
    }

    // She forgets the third: the profile holds the others and nothing of it.
    let said = tool(&carol, "forget_memory", json!({"episode_id": ids[2]})).await;
    assert!(said.starts_with("forgot episode"), "{said}");
    // A session's transcript keeps none of a note's words: not as she typed them, nor in the call that wrote it,
    // nor in a forget's.
    let (status, body) = post(
        &format!("{s}/transcripts?org=acme"),
        &carol,
        &json!({"harness": "claude-code", "repo": "launch", "session_id": "s-xpnote", "from": 0,
                "text": "Claude Code session s-xpnote in launch: its transcript from entry 0.\n\n\
                         User:\n  /ampup-memory:remember xpfoldtwo preference\n\n\
                         Claude called mcp__memory__remember_memory (call 1):\n  {\"body\": \"xpfoldtwo preference\"}\n\n\
                         Claude:\n  remembered\n\n\
                         User:\n  /ampup-memory:forget xpfoldtwo\n\n\
                         Claude called mcp__memory__forget_memory (call 2):\n  {\"matching\": \"xpfoldtwo\"}\n\n\
                         Claude called mcp__memory__forget_memory (call 3):\n  {\"episode_id\": \"e1\", \"sentence\": \"xpfoldtwo preference\"}\n\n\
                         Claude:\n  listed it"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let part = serde_json::from_str::<Value>(&body).unwrap()["episode_id"]
        .as_str()
        .unwrap()
        .to_string();
    let kept = store
        .episode_bodies(&acme, vec![part.clone()])
        .await
        .unwrap()
        .remove(&part)
        .expect("the transcript part");
    let kept = String::from_utf8(kept).unwrap();
    assert!(
        kept.contains("remember_memory")
            && kept.contains("forget_memory")
            && !kept.contains("xpfoldtwo"),
        "{kept}"
    );
    // Her agent's answer quotes it in her session's record: forgetting the note says such copies may remain, and
    // her words find them.
    assert!(
        said.contains("Records of your sessions may still quote it"),
        "{said}"
    );
    let opened = tool(
        &carol,
        "start_session",
        json!({"harness": "test", "context": "remember a preference"}),
    )
    .await;
    let quoting = opened
        .split("\"session_id\":")
        .nth(1)
        .and_then(|s| s.split('"').nth(1))
        .unwrap_or_else(|| panic!("no session id: {opened}"))
        .to_string();
    let ended = tool(
        &carol,
        "end_session",
        json!({"session_id": quoting, "transcript": "User: remember a preference\nClaude: remembered xpfoldtwo",
               "outcome": "remembered xpfoldtwo"}),
    )
    .await;
    assert!(ended.contains("\"ended\""), "{ended}");
    let _ = memstore::sessions::flush().await;
    let listed = tool(&carol, "forget_memory", json!({"matching": "xpfoldtwo"})).await;
    assert!(
        listed.contains("Records of your sessions holding") && listed.contains(&quoting),
        "{listed}"
    );
    // She forgets that record by the id listed: no session's start hands it any more.
    let record = listed
        .lines()
        .find(|l| l.contains(&quoting))
        .and_then(|l| l.strip_prefix("- "))
        .and_then(|l| l.split(':').next())
        .unwrap_or_else(|| panic!("no record id: {listed}"))
        .to_string();
    let said = tool(&carol, "forget_memory", json!({"episode_id": record})).await;
    assert!(said.starts_with("forgot episode"), "{said}");
    let t = Instant::now();
    loop {
        let (id, body) = profile().await.expect("her profile");
        if id != folded {
            assert!(
                !body.contains("xpfoldtwo"),
                "the forgotten note in her profile: {body}"
            );
            for t in ["xpfoldzero", "xpfoldone", "xpfoldthree", "xpfoldfour"] {
                assert!(body.contains(t), "{t} left her profile: {body}");
            }
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "her profile was never repaired: {body}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // What a session's start hands, with what she asked, and its first ask, after a start with nothing asked.
    let task = "how should I indent this file, with spaces?";
    let handed = tool(
        &carol,
        "start_session",
        json!({"harness": "test", "context": task}),
    )
    .await;
    assert!(
        !handed.contains("xpfoldtwo") && handed.contains("xpfoldzero"),
        "{handed}"
    );
    let started = tool(&carol, "start_session", json!({"harness": "test"})).await;
    let sid = serde_json::from_str::<Value>(&started).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let handed = tool(
        &carol,
        "get_advice",
        json!({"session_id": sid, "question": task}),
    )
    .await;
    assert!(
        !handed.contains("xpfoldtwo") && handed.contains("xpfoldzero"),
        "{handed}"
    );
    let read = tool(&carol, "get_episode", json!({"document": doc})).await;
    assert!(
        !read.contains("xpfoldtwo") && read.contains("xpfoldzero"),
        "{read}"
    );
    // The version folded before, which held it, is read by no one: not her, not acme's admin.
    for bearer in [&carol, &alice] {
        let read = tool(
            bearer,
            "get_episode",
            json!({"episode_id": folded, "whole": true}),
        )
        .await;
        assert_eq!(read, "no such episode (or not visible)");
        let (_, raw) = post(
            &format!("{s}/episode?org=acme"),
            bearer,
            &json!({"calls": [[folded]]}),
        )
        .await;
        assert!(!raw.contains("xpfold"), "{raw}");
    }

    // A record her notes dream wrote while it ran, quoting a session of hers (the dream is retired: a store may still
    // hold its records). She reads it until it is retired, and then no one does; it stays stored until she is
    // forgotten below.
    let (dream_key, dream_id) = crate::isolation::legacy_notes_dream_record(
        &store,
        &acme,
        "carol@acme.com",
        &folded,
        "xpdreamsaid we indent with tabs now",
    )
    .await;
    let t = Instant::now();
    loop {
        let read = tool(&carol, "get_episode", json!({"document": dream_key})).await;
        if read.contains("xpdreamsaid") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "{read}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        memstore::notes_dream::retire(&store, &acme).await.unwrap(),
        1
    );
    let t = Instant::now();
    loop {
        let read = tool(&carol, "get_episode", json!({"document": dream_key})).await;
        if !read.contains("xpdreamsaid") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "{read}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let handed = tool(
        &carol,
        "start_session",
        json!({"harness": "test", "context": task}),
    )
    .await;
    assert!(
        handed.contains("xpfoldzero") && !handed.contains("xpdreamsaid"),
        "{handed}"
    );

    // Her sessions' own records, committed since a search last built what reads see, may wait for its next build;
    // a forget never does, though another writer made it: the server's search stops finding what she forgot as
    // soon as it reads the tables past the forget (its snapshot is up to a second old).
    let search = || {
        tool(
            &carol,
            "search_memory",
            json!({"query": "xpfoldthree", "k": 10}),
        )
    };
    assert!(search().await.contains(&ids[3]), "the fourth note is found");
    let opened = tool(
        &carol,
        "start_session",
        json!({"harness": "test", "context": "tidy the build"}),
    )
    .await;
    let sid = opened
        .split("\"session_id\":")
        .nth(1)
        .and_then(|s| s.split('"').nth(1))
        .unwrap_or_else(|| panic!("no session id: {opened}"))
        .to_string();
    let ended = tool(
        &carol,
        "end_session",
        json!({"session_id": sid, "transcript": "User: tidy the build\nClaude: tidied", "outcome": "done"}),
    )
    .await;
    assert!(ended.contains("\"ended\""), "{ended}");
    assert!(search().await.contains(&ids[3]), "the fourth note is found");
    assert!(
        store
            .forget(&acme, "carol@acme.com", &ids[3], |_| true)
            .await
            .unwrap(),
        "she forgot the fourth note"
    );
    // Each search here may be served main's last state while the next is built; in a debug build each such read
    // is checked against a fresh build of the same tables, and refused if it held what was forgotten.
    let t = Instant::now();
    loop {
        let found = search().await;
        assert!(
            !found.contains("visibility oracle"),
            "a lagged search held what she forgot: {found}"
        );
        if !found.contains(&ids[3]) {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "a search still finds what she forgot: {found}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        memstore::metrics::VIS_ORACLE_DIVERGENCE.get(),
        0,
        "a lagged read held what a fresh build took away"
    );

    // Acme's admin forgets Carol: every version of her profile goes from every file, with her notes.
    assert!(
        !in_files("xpfoldzero").is_empty() && !files_with(&warehouse, &dream_id).is_empty(),
        "her notes, profile and notes dream are stored"
    );
    // A session she ends just before: its transcript is held for the next flush, not committed by its end.
    let ended = tool(
        &carol,
        "end_session",
        json!({"session_id": "held-transcript-session", "task": "tidy the docs",
               "transcript": "User: tidy the docs, xpheldtranscript\nClaude: tidied", "outcome": "done"}),
    )
    .await;
    assert!(ended.contains("\"ended\""), "{ended}");
    // A session of hers running in acme, which Bob's agent is told of as he starts on the same work
    // (`memstore::same_work`).
    let start = |bearer: &str, context: &str| {
        let (bearer, context) = (bearer.to_string(), context.to_string());
        async move {
            let args = json!({"harness": "claude-code", "repo": "docs", "context": context});
            let (_, raw) =
                crate::isolation::mcp_call(s, "?org=acme", &bearer, "start_session", args).await;
            serde_json::from_str::<Value>(&crate::isolation::tool_text(&raw).0)
                .unwrap_or_else(|e| panic!("no start: {e}: {raw}"))
        }
    };
    start(&carol, "xpsamework tidy the docs DOC-7").await;
    let t = Instant::now();
    loop {
        let v = start(&bob, "the docs DOC-7 need tidying").await;
        if v["working_now"].to_string().contains("carol@acme.com") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "bob was never told of carol's session: {v}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // Forgotten, her session is told to no one, at once.
    let v = start(&bob, "the docs DOC-7 still need tidying").await;
    assert!(
        !v.to_string().contains("carol@acme.com") && !v.to_string().contains("xpsamework"),
        "her session outlived her forget: {v}"
    );
    // The flush after the forget writes nothing of hers: her held transcript is dropped, not committed.
    memstore::sessions::flush().await.unwrap();
    assert_eq!(
        in_files("xpheldtranscript"),
        Vec::<PathBuf>::new(),
        "her session's transcript, held when she was forgotten, was written after"
    );
    assert!(
        profile().await.is_none(),
        "her profile after she was forgotten"
    );
    for t in tags {
        assert_eq!(in_files(t), Vec::<PathBuf>::new(), "{t} still stored");
    }
    let dream_files: Vec<PathBuf> = files_with(&warehouse, &dream_id)
        .into_iter()
        .filter(|f| f.to_string_lossy().contains("/episodes/"))
        .collect();
    assert_eq!(
        dream_files,
        Vec::<PathBuf>::new(),
        "her notes dream's record"
    );
    assert!(
        !in_files("xpbobkeeps").is_empty(),
        "bob's note went with her"
    );
}

/// A fold racing a forget leaves nothing of what was forgotten (`memstore::profile`). Carol tells her agent five
/// things in acme, which folds profiles; her profile's fold reads them and is held at its model call. Acme's admin
/// forgets Carol meanwhile, and then the fold goes on: it checks her notes again right before and after it commits,
/// finds none, and writes nothing, so none of her words is in any file of the warehouse or the index. Bob's note
/// stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_fold_racing_a_forget_leaves_nothing_of_what_was_forgotten() {
    if !crate::own_process(
        "offboarding::a_fold_racing_a_forget_leaves_nothing_of_what_was_forgotten",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&warehouse).unwrap();
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (open, gate) = tokio::sync::watch::channel(false);
    let model = crate::isolation::gated_profile_model((asked.clone(), gate)).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_INDEX_URI", &index_dir);
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &model);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_KEEP", "off");
        std::env::set_var("AMPUP_MEMORY_TEST", "body_ttl_ms=2000");
    }
    let roots = [warehouse.as_path(), index_dir.as_path()];
    let in_files =
        |tag: &str| -> Vec<PathBuf> { roots.iter().flat_map(|r| files_with(r, tag)).collect() };
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let (listener, port) = bound();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            token_auth: Some(token_auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::get(s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}, {"user": "carol@acme.com"}]}),
        json!({"op": "set_settings", "org": "acme", "settings": {"profile": true}}),
    ] {
        admin(s, change).await;
    }
    let [alice, bob, carol] =
        ["alice@acme.com", "bob@acme.com", "carol@acme.com"].map(|u| id_token(&issuer, u));
    let remember = |bearer: &str, body: String| {
        let bearer = bearer.to_string();
        async move {
            let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "remember_memory", "arguments": {"source": "notes", "body": body}}});
            let (_, raw) = post(&format!("{s}/mcp?org=acme"), &bearer, &call).await;
            assert!(raw.contains("visible to user:"), "{raw}");
        }
    };
    let tags = [
        "xpracezero",
        "xpraceone",
        "xpracetwo",
        "xpracethree",
        "xpracefour",
    ];
    for t in tags {
        remember(&carol, format!("{t} preference: indent with spaces")).await;
    }
    remember(&bob, "xpracebobkeeps owner note".to_string()).await;
    // Her fold has read her notes and waits on its model call.
    let t = Instant::now();
    while asked.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "no fold asked the model"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for t in tags {
        assert!(!in_files(t).is_empty(), "{t} is stored");
    }
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // The fold goes on, and has done what it would before this looks.
    open.send(true).unwrap();
    let acme = Scope::org("acme").unwrap();
    let doc = memstore::profile::document("carol@acme.com");
    let carol_reads = memstore::Principal::new("carol@acme.com", &[]);
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(5) {
        let session = store.pin(&acme, memstore::MAIN).await.unwrap();
        let read = session
            .document(&store, &carol_reads, &doc, None)
            .await
            .unwrap()
            .map(|(id, _, body)| (id, String::from_utf8_lossy(&body).into_owned()));
        assert!(
            read.is_none(),
            "a profile of hers after she was forgotten: {read:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    for t in tags {
        assert_eq!(
            in_files(t),
            Vec::<PathBuf>::new(),
            "{t} stored after she was forgotten"
        );
    }
    assert!(
        !in_files("xpracebobkeeps").is_empty(),
        "bob's note went with her"
    );
    // A body read is held for a while; one deleted by another process (a purge, offboarding) isn't served past that.
    let body_file = files_with(&warehouse, "xpracebobkeeps")
        .into_iter()
        .find(|p| p.parent().is_some_and(|d| d.ends_with("bodies")))
        .expect("bob's note has a body");
    let id = body_file.file_name().unwrap().to_str().unwrap().to_string();
    let bob_reads = memstore::Principal::new("bob@acme.com", &[]);
    let read = || async {
        let session = store.pin(&acme, memstore::MAIN).await.unwrap();
        session.episode_body(&store, &bob_reads, &id).await.unwrap()
    };
    assert!(
        read()
            .await
            .is_some_and(|b| String::from_utf8_lossy(&b).contains("xpracebobkeeps")),
        "bob reads his note"
    );
    std::fs::remove_file(&body_file).unwrap();
    let t = Instant::now();
    while read().await.is_some() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "a body deleted elsewhere is still served"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A delete by source takes what of a session's conversation had arrived by then, though another server holds it and
/// writes it after the delete: the first time its source is deleted and each time after, and where a later part says
/// some of it again (whole in place of cut short, or beside what came after). What arrives after the delete is kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_by_source_takes_what_another_server_holds() {
    use crate::isolation::{ACME_KEY, ADMIN_KEY, platform_call, platform_servers};
    use reqwest::Method;
    if !crate::own_process("offboarding::a_delete_by_source_takes_what_another_server_holds") {
        return;
    }
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        // What is held is written when this says so.
        std::env::set_var("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600");
    }
    let dir = tempfile::tempdir().unwrap();
    let (servers, store) = platform_servers(dir.path(), 2).await;
    let (holder, other) = (servers[0].as_str(), servers[1].as_str());
    let user = [("x-memstore-tenant", "t_held"), ("x-memstore-user", "u1")];
    let ask = async |path: &str, body: Value| -> Value {
        let (status, said) =
            platform_call(holder, Method::POST, path, ACME_KEY, &user, Some(&body)).await;
        assert_eq!(status, 200, "{path}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    let start = async || {
        let v = ask("/sessions", json!({"task": "draft the renewal"})).await;
        v["session_id"].as_str().unwrap().to_string()
    };
    let (parts, whole) = (start().await, start().await);
    let stop = async |id: &str, part: Option<(u64, u64)>, said: &str| {
        let mut body =
            json!({"session_id": id, "event": {"kind": "stop"}, "conversation_so_far": said});
        if let Some((from, to)) = part {
            body["conversation_from"] = json!(from);
            body["conversation_to"] = json!(to);
        }
        ask("/advice", body).await;
    };
    let (_, body) =
        platform_call(holder, Method::GET, "/tenants/t_held", ACME_KEY, &[], None).await;
    let org = serde_json::from_str::<Value>(&body).unwrap()["org"]
        .as_str()
        .unwrap_or_else(|| panic!("{body}"))
        .to_string();
    let scope = Scope::org(&org).unwrap();
    // What a reader finds of session `id`'s conversation once all that is held is written.
    let read = async |id: &str| -> Vec<String> {
        memstore::sessions::flush().await.unwrap();
        // The tables as they are now, none held from before.
        let store = Store::new(store.catalog());
        let main = store.pin(&scope, memstore::MAIN).await.unwrap();
        let vis = main.vis();
        let ids: Vec<String> = vis
            .document_versions(&format!("sessions/{id}/conversation"))
            .into_iter()
            .flat_map(|(_, versions)| versions)
            .filter(|v| !vis.is_gone(v))
            .map(String::from)
            .collect();
        let mut said: Vec<String> = store
            .episode_bodies(&scope, ids)
            .await
            .unwrap()
            .into_values()
            .map(|b| String::from_utf8(b).unwrap())
            .collect();
        said.sort();
        said
    };
    stop(&parts, Some((0, 2)), "User: xheldfirst").await;
    stop(&whole, None, "User: xwholefirst").await;
    assert_eq!(read(&parts).await, ["User: xheldfirst"]);
    assert_eq!(read(&whole).await, ["User: xwholefirst"]);
    let delete = async |id: &str| {
        let tail = format!(":session:{id}:conversation");
        let written = store.current_episodes(&scope).await.unwrap();
        let source = written.into_values().map(|e| e.source);
        let source = source.into_iter().find(|s| s.ends_with(&tail)).unwrap();
        let url = format!("{other}/retract?org={org}");
        let t = Instant::now();
        loop {
            let (status, said) = post(&url, ADMIN_KEY, &json!({"source": source})).await;
            // The other server may not have read the new org yet.
            if status == 400 && said.contains("no org") && t.elapsed() < Duration::from_secs(30) {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            assert_eq!(status, 200, "{said}");
            break;
        }
    };

    stop(&parts, Some((2, 4)), "User: xheldone").await;
    delete(&parts).await;
    stop(&parts, Some((4, 6)), "User: xheldnew").await;
    assert_eq!(read(&parts).await, ["User: xheldnew"], "the first delete");

    stop(&parts, Some((6, 8)), "User: xheldtwo").await;
    delete(&parts).await;
    stop(&parts, Some((8, 10)), "User: xheldnewer").await;
    assert_eq!(read(&parts).await, ["User: xheldnewer"], "deleted again");

    // One its hook cut short, sent whole after the delete; and one sent again with more, told another way.
    let end = "Claude: xheldend, the renewal is drafted and sent to the owner";
    // The server drops the rest of the line its hook cut.
    let cut = format!("[\u{2026} 900 characters left out \u{2026}]\nhalf a line\n{end}");
    stop(&parts, Some((10, 12)), &cut).await;
    stop(&parts, Some((12, 14)), "User: xheldwide").await;
    delete(&parts).await;
    stop(&parts, Some((10, 12)), &format!("User: xheldstart\n{end}")).await;
    stop(&parts, Some((12, 16)), "User: xheldwide, and xheldmore").await;
    stop(&parts, Some((16, 18)), "User: xheldlast").await;
    assert_eq!(
        read(&parts).await,
        ["User: xheldlast"],
        "a part that says some of a deleted one again"
    );
    for t in ["xheldstart", "xheldmore"] {
        let left = files_with(dir.path(), t);
        assert!(left.is_empty(), "{t} is stored: {left:?}");
    }

    // The record of a session's end, held as the other server deletes its source; and one of an end after the delete.
    let (ended, later) = (start().await, start().await);
    let end = async |id: &str, said: &str| {
        let end =
            json!({"session_id": id, "transcript": format!("User: {said}"), "outcome": "sent"});
        ask("/sessions/end", end).await;
    };
    let records = async |id: &str| -> Vec<String> {
        memstore::sessions::flush().await.unwrap();
        let (now, tail) = (
            Store::new(store.catalog()),
            format!(":memstore:session:{id}"),
        );
        let all = now.current_episodes(&scope).await.unwrap();
        let ids = all.into_values().filter(|e| e.source.ends_with(&tail));
        let ids = ids.map(|e| e.episode_id).collect();
        let bodies = now.episode_bodies(&scope, ids).await.unwrap();
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        bodies.into_values().map(text).collect()
    };
    end(&ended, "xendheld").await;
    let written = store.current_episodes(&scope).await.unwrap();
    let theirs = format!(":memstore:session:{whole}:conversation");
    let theirs = written
        .into_values()
        .map(|e| e.source)
        .find(|s| s.ends_with(&theirs));
    let theirs = theirs.unwrap();
    for id in [&ended, &later] {
        let source = theirs.replace(&format!("{whole}:conversation"), id);
        let url = format!("{other}/retract?org={org}");
        let (status, said) = post(&url, ADMIN_KEY, &json!({"source": source})).await;
        assert_eq!(status, 200, "{said}");
    }
    assert_eq!(
        records(&ended).await,
        Vec::<String>::new(),
        "held as it was deleted"
    );
    end(&later, "xendlater").await;
    let after = records(&later).await;
    assert!(
        after.len() == 1 && after[0].contains("xendlater"),
        "{after:?}"
    );

    // A conversation sent whole is one document: its versions after the delete stay.
    stop(&whole, None, "User: xwholeone").await;
    delete(&whole).await;
    stop(&whole, None, "User: xwholenew").await;
    assert_eq!(read(&whole).await, ["User: xwholenew"], "a new version");
}

/// Which came first, a delete by source or what a server holds of a session, is told by the ledger: whether the server
/// that deletes has its clock behind the holder's or ahead of it, what arrived before the delete isn't written, nor
/// what says some of it again, and what arrives after it is kept. A session's record and its conversation alike.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_by_source_is_told_from_what_came_after_by_the_ledger() {
    use crate::isolation::{ACME_KEY, platform_call, platform_servers};
    use reqwest::Method;
    if !crate::own_process(
        "offboarding::a_delete_by_source_is_told_from_what_came_after_by_the_ledger",
    ) {
        return;
    }
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        std::env::set_var("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600");
        // The holder doesn't read of another server's delete by itself.
        std::env::set_var("AMPUP_MEMORY_MAX_STALENESS_MS", "60000");
    }
    let (mut found, mut wanted) = (vec![], vec![]);
    for (clock, ahead) in [("behind", false), ("ahead", true)] {
        let dir = tempfile::tempdir().unwrap();
        let (servers, store) = platform_servers(dir.path(), 1).await;
        let user = [("x-memstore-tenant", "t_held"), ("x-memstore-user", "u1")];
        let ask = async |path: &str, body: Value| -> Value {
            let (status, said) = platform_call(
                &servers[0],
                Method::POST,
                path,
                ACME_KEY,
                &user,
                Some(&body),
            )
            .await;
            assert_eq!(status, 200, "{path}: {said}");
            serde_json::from_str(&said).unwrap()
        };
        let start = async || {
            let v = ask("/sessions", json!({"task": "draft the renewal"})).await;
            v["session_id"].as_str().unwrap().to_string()
        };
        let stop = async |id: &str, part: Option<(u64, u64)>, said: &str| {
            let mut body =
                json!({"session_id": id, "event": {"kind": "stop"}, "conversation_so_far": said});
            if let Some((from, to)) = part {
                body["conversation_from"] = json!(from);
                body["conversation_to"] = json!(to);
            }
            ask("/advice", body).await;
        };
        let end = async |id: &str, said: &str| {
            let end =
                json!({"session_id": id, "transcript": format!("User: {said}"), "outcome": "sent"});
            ask("/sessions/end", end).await;
        };
        let first = start().await;
        let (_, body) = platform_call(
            &servers[0],
            Method::GET,
            "/tenants/t_held",
            ACME_KEY,
            &[],
            None,
        )
        .await;
        let org = serde_json::from_str::<Value>(&body).unwrap()["org"].clone();
        let scope = Scope::org(org.as_str().unwrap()).unwrap();
        // How the sources of their sessions begin.
        stop(&first, None, "User: xclockfirst").await;
        memstore::sessions::flush().await.unwrap();
        let written = store.current_episodes(&scope).await.unwrap();
        let tail = format!("{first}:conversation");
        let signed = written
            .into_values()
            .find_map(|e| e.source.strip_suffix(&tail).map(String::from));
        let signed = signed.unwrap();
        let other = Store::new(store.catalog()).with_clock_offset(Duration::from_secs(5), ahead);
        let delete = async |rest: String| {
            let target = AclTarget::Source(format!("{signed}{rest}"));
            other
                .retract_episodes(&scope, "test", &target)
                .await
                .unwrap();
        };
        // Which of `said` a reader finds once all that is held is written.
        let mut read = async |case: &str, said: &[&str], want: &[&str]| {
            memstore::sessions::flush().await.unwrap();
            let now = Store::new(store.catalog());
            let ids = now.current_episodes(&scope).await.unwrap();
            let bodies = now.episode_bodies(&scope, ids.into_keys().collect()).await;
            let all: Vec<String> = bodies
                .unwrap()
                .into_values()
                .map(|b| String::from_utf8(b).unwrap())
                .collect();
            let there = said.iter().filter(|s| all.iter().any(|b| b.contains(**s)));
            let there: Vec<String> = there.map(|s| s.to_string()).collect();
            found.push(format!("{clock}, {case}: {there:?}"));
            wanted.push(format!("{clock}, {case}: {want:?}"));
        };

        let (before, after) = (start().await, start().await);
        end(&before, "xrecordbefore").await;
        delete(before.clone()).await;
        read("a record", &["xrecordbefore"], &[]).await;
        delete(after.clone()).await;
        end(&after, "xrecordafter").await;
        read("a later record", &["xrecordafter"], &["xrecordafter"]).await;

        let whole = start().await;
        stop(&whole, None, "User: xwholebefore").await;
        delete(format!("{whole}:conversation")).await;
        read("a conversation", &["xwholebefore"], &[]).await;
        delete(format!("{whole}:conversation")).await;
        stop(&whole, None, "User: xwholeafter").await;
        let after = ["xwholeafter"];
        read("a later conversation", &after, &after).await;

        let same = start().await;
        stop(&same, None, "User: xsameagain").await;
        delete(format!("{same}:conversation")).await;
        read("one sent twice", &["xsameagain"], &[]).await;
        stop(&same, None, "User: xsameagain").await;
        read("the same, later", &["xsameagain"], &["xsameagain"]).await;

        let parts = start().await;
        stop(&parts, Some((0, 2)), "User: xpartbefore").await;
        delete(format!("{parts}:conversation")).await;
        stop(&parts, Some((2, 4)), "User: xpartafter").await;
        let after = ["xpartafter"];
        read("parts", &["xpartbefore", "xpartafter"], &after).await;

        // One held, and one on main, each said again with more after its delete.
        let again = start().await;
        stop(&again, Some((0, 2)), "User: xheldfirst").await;
        delete(format!("{again}:conversation")).await;
        stop(&again, Some((0, 4)), "User: xheldfirst, and xheldagain").await;
        read("one held, again", &["xheldfirst", "xheldagain"], &[]).await;
        stop(&again, Some((4, 6)), "User: xmainfirst").await;
        read("one on main", &["xmainfirst"], &["xmainfirst"]).await;
        delete(format!("{again}:conversation")).await;
        stop(&again, Some((4, 8)), "User: xmainfirst, and xmainagain").await;
        read("one on main, again", &["xmainfirst", "xmainagain"], &[]).await;
        // Said again before the delete, and held as it is made.
        stop(&again, Some((8, 10)), "User: xmainnext").await;
        read("another on main", &["xmainnext"], &["xmainnext"]).await;
        stop(&again, Some((8, 12)), "User: xmainnext, and xmainheld").await;
        delete(format!("{again}:conversation")).await;
        read("held, of one on main", &["xmainnext", "xmainheld"], &[]).await;
        // Nothing is stored of a conversation or a part that isn't written.
        for said in [
            "xwholebefore",
            "xpartbefore",
            "xheldagain",
            "xmainagain",
            "xmainheld",
        ] {
            let left = files_with(dir.path(), said);
            found.push(format!("{clock}, {said} stored: {}", !left.is_empty()));
            wanted.push(format!("{clock}, {said} stored: false"));
        }
    }
    assert_eq!(found, wanted);
}

/// A session whose record is deleted by its source while a server holds it reads as one whose record had been written:
/// it is listed nowhere and judged no more, and a purge with nothing else to take erases what its rows say. What the
/// session is sent after the delete stays, and what deletes the record is the engine, by the record's own id.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_goes_with_its_record_deleted_while_it_was_held() {
    if !crate::own_process("offboarding::a_session_goes_with_its_record_deleted_while_it_was_held")
    {
        return;
    }
    let url = crate::advice_versions::model(Default::default()).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_LLM", "openai"),
            ("AMPUP_MEMORY_LLM_URL", url.as_str()),
            ("AMPUP_MEMORY_LLM_KEY", "stand-in"),
            ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let judge = memstore::extract::Extractor::from_env().unwrap().unwrap();
    // SAFETY: as above.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_LLM", "off"),
            ("AMPUP_MEMORY_DECIDE", "off"),
            ("AMPUP_MEMORY_GRADE", "off"),
            ("AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS", "0"),
            ("AMPUP_MEMORY_SESSION_SWEEP_SECS", "36000"),
            // What is held is written when this says so.
            ("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let held = DemoteMidForget::on(store.catalog());
    let urls = servers(&store, &issuer, vec![held.clone() as Arc<dyn Catalog>]).await;
    let create = json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"});
    admin(&urls[0], create).await;
    let scope = Scope::org("acme").unwrap();
    let ns = scope.namespace();
    store.ensure_scope(&scope).await.unwrap();
    let alice = id_token(&issuer, "alice@acme.com");
    let ask = async |path: &str, body: Value| -> Value {
        let (status, said) = post(&format!("{}{path}?org=acme", urls[0]), &alice, &body).await;
        assert_eq!(status, 200, "{path} {body}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    let flush = async || {
        memstore::sessions::flush().await.unwrap();
    };
    let now = || Store::new(store.catalog());
    // A session opened with `xask<tag>`, a part of its conversation written.
    let begun = async |tag: &str| -> String {
        let v = ask(
            "/sessions",
            json!({"context": format!("xask{tag} renewal")}),
        )
        .await;
        let id = v["session_id"].as_str().unwrap().to_string();
        let part = json!({"session_id": id, "event": {"kind": "stop"}, "conversation_from": 0,
                          "conversation_to": 2, "conversation_so_far": format!("User: xpart{tag}")});
        ask("/advice", part).await;
        flush().await;
        id
    };
    let end = async |id: &str, tag: &str| {
        let end = json!({"session_id": id, "outcome": format!("xoutcome{tag}"), "reward": 0.5,
                         "reason": format!("xwhy{tag}"), "transcript": format!("User: xsaid{tag}")});
        ask("/sessions/end", end).await;
    };
    let source = |id: &str| format!("mcp:remember_memory:alice@acme.com:memstore:session:{id}");
    let other = now();
    let delete = async |id: &str| {
        let target = AclTarget::Source(source(id));
        let gone = other.retract_episodes(&scope, "test", &target).await;
        gone.unwrap().len()
    };
    let row = async |id: &str| {
        let log = memstore::qa_log::list_ids(&now(), &scope, &[id]).await;
        log.unwrap().into_iter().next()
    };
    let records = async |id: &str| {
        let all = now().current_episodes(&scope).await.unwrap();
        all.values().filter(|e| e.source == source(id)).count()
    };
    let words = |tag: &str| {
        ["xask", "xoutcome", "xwhy", "xsaid"]
            .into_iter()
            .filter(|w| !files_with(dir.path(), &format!("{w}{tag}")).is_empty())
            .collect::<Vec<_>>()
    };
    // No admin is shown any of session `id`, once their server reads what was committed by now.
    let unseen = async |id: &str, tag: &str| {
        for op in ["activity", "conversation"] {
            let up = Instant::now();
            loop {
                let q = json!({"op": op, "org": "acme", "id": id, "full": true});
                let (_, said) = post(&format!("{}/admin", urls[0]), ADMIN_KEY, &q).await;
                if !["xask", "xoutcome", "xwhy", "xsaid"]
                    .iter()
                    .any(|w| said.contains(&format!("{w}{tag}")))
                {
                    break;
                }
                assert!(
                    up.elapsed() < Duration::from_secs(30),
                    "{tag}, {op}: {said}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };

    let (gone, stays) = (begun("gone").await, begun("stays").await);
    end(&gone, "gone").await;
    end(&stays, "stays").await;
    assert_eq!(delete(&gone).await, 0, "it was written before the delete");
    // As its record is deleted by its id, it is held still, and its session's row not written.
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    held.before(&ns, memstore::RETRACTIONS, 1, {
        let (seen, catalog, scope, gone) =
            (seen.clone(), store.catalog(), scope.clone(), gone.clone());
        move || {
            let (seen, store) = (seen.clone(), Store::new(catalog.clone()));
            let (scope, gone) = (scope.clone(), gone.clone());
            async move {
                let l = memstore::qa_log::list_ids(&store, &scope, &[&gone]).await;
                let open = l.unwrap()[0].answer.is_none();
                let held = memstore::sessions::records_held();
                seen.lock().unwrap().push((open, held));
            }
        }
    });
    flush().await;
    assert_eq!(*seen.lock().unwrap(), [(true, 2)]);
    assert!(row(&gone).await.is_none(), "listed");
    assert_eq!(records(&gone).await, 0);
    unseen(&gone, "gone").await;
    let vis = now()
        .fresh_visibility(&scope, memstore::MAIN)
        .await
        .unwrap();
    let last = now().ledger_rows(&scope).await.unwrap().into_iter();
    let by = last.filter(|r| vis.actor(&r.0) == Some("memstore:sessions"));
    assert_eq!(by.count(), 1, "deleted by the engine");
    let l = row(&stays).await.expect("the control");
    assert_eq!((l.episodes.len(), records(&stays).await), (1, 1));

    // The sweep makes no record of it again from its conversation.
    let hour = Duration::from_secs(3600);
    let signed = |a: &str| format!("mcp:remember_memory:{a}:");
    let by = now();
    let swept = memstore::sessions::sweep(&by, &scope, Some(&judge), true, hour, signed);
    swept.await.unwrap();
    flush().await;
    assert!(row(&gone).await.is_none(), "listed once swept");
    assert_eq!(records(&gone).await, 0, "written again by the sweep");
    let judged = |l: &memstore::qa_log::Logged| l.session.as_ref().unwrap().verdicts.is_some();
    assert!(judged(&row(&stays).await.unwrap()), "the control");

    assert_eq!(
        words("gone"),
        ["xask", "xoutcome", "xwhy"],
        "before a purge"
    );
    let purge = async || {
        let done = now().purge_retracted_in(&ns).await.unwrap();
        (done.episodes, done.answers > 0)
    };
    assert_eq!(purge().await, (0, true));
    assert_eq!(words("gone"), [""; 0], "after it");
    assert_eq!(purge().await, (0, false), "purged again");
    assert_eq!(words("stays").len(), 4, "the control");
    assert!(row(&stays).await.is_some(), "the control");

    // One that ended idle before the delete and went on after it, before the first record was written.
    let id = begun("more").await;
    let who = memstore::Principal::from_parts("alice@acme.com".into(), vec![]);
    let ends = async |with: Value| {
        let l = memstore::sessions::find(&store, &scope, &who, &id).await;
        let (l, me) = (l.unwrap(), "alice@acme.com");
        memstore::sessions::end(&store, &scope, me, &signed(me), l, &with, None)
            .await
            .unwrap();
    };
    ends(Value::Null).await;
    assert_eq!(delete(&id).await, 0);
    ends(json!({"outcome": "xoutcomemore", "transcript": "User: xsaidmore"})).await;
    assert_eq!(memstore::sessions::records_held(), 2);
    flush().await;
    let l = row(&id)
        .await
        .expect("listed by what came after the delete");
    assert_eq!(l.answer.as_deref(), Some("xoutcomemore"));
    assert_eq!((l.episodes.len(), records(&id).await), (1, 1));
}

/// A stand-in for the model at `url`, whose calls each wait until the sender given for it says to go on.
pub(crate) async fn gate(
    url: &str,
) -> (
    String,
    tokio::sync::mpsc::UnboundedReceiver<tokio::sync::oneshot::Sender<()>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let here = listener.local_addr().unwrap().to_string();
    let to = url.split("://").nth(1).unwrap();
    let to = to.split('/').next().unwrap().to_string();
    let here = url.replace(&to, &here);
    let (asked, calls) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let (to, asked) = (to.clone(), asked.clone());
            tokio::spawn(async move {
                let (go, told) = tokio::sync::oneshot::channel();
                let _ = asked.send(go);
                let _ = told.await;
                let mut model = tokio::net::TcpStream::connect(&to).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut conn, &mut model).await;
            });
        }
    });
    (here, calls)
}

/// The grader's answer: a request that says "always" sets its own words as a rule.
pub(crate) fn rule_said(prompt: &str) -> String {
    let said = prompt
        .lines()
        .filter_map(|l| l.trim().strip_prefix("\"request\": \""));
    match said
        .map(|l| l.trim_end_matches([',', '"']))
        .find(|l| l.contains("always"))
    {
        Some(rule) => json!({"1": {"why": "w", "grade": "corrected", "rule": rule}}).to_string(),
        None => "{}".into(),
    }
}

/// A standing rule a person's session set becomes a note of theirs only from what they haven't forgotten: not where a
/// server whose tables are from before the forget grades the session, nor where the forget lands while the grader reads
/// it, or before the rule is kept; and not from a session a call of which asked that nothing they said be kept. A
/// session graded beside them gives its note.
#[tokio::test(flavor = "multi_thread")]
async fn a_rule_from_what_was_forgotten_is_never_kept() {
    if !crate::own_process("offboarding::a_rule_from_what_was_forgotten_is_never_kept") {
        return;
    }
    let url = crate::isolation::chat_stand_in(rule_said).await;
    let (url, mut calls) = gate(&url).await;
    let hold = tempfile::tempdir().unwrap();
    let held = format!("train_log_hold={};reads_apart_ms=50", hold.path().display());
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        for (k, v) in [
            // Only the grader asks the stand-in, and only as this test sweeps.
            ("AMPUP_MEMORY_ADVICE", "off"),
            ("AMPUP_MEMORY_ADVICE_ROUTE", "off"),
            ("AMPUP_MEMORY_COMPILE", "off"),
            ("AMPUP_MEMORY_DREAM", "off"),
            ("AMPUP_MEMORY_DECIDE", "off"),
            ("AMPUP_MEMORY_MODEL_CACHE", "off"),
            ("AMPUP_MEMORY_LLM", "openai"),
            ("AMPUP_MEMORY_LLM_URL", &url),
            ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
            ("AMPUP_MEMORY_SESSION_SWEEP_SECS", "3600"),
            ("AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS", "0"),
            ("AMPUP_MEMORY_TEST", &held),
            // What is held is written when this says so.
            ("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let base = dir.path().join("index").display().to_string();
    // The tables as they are, none held from before.
    let now = || Store::new(catalog.clone()).with_index_base(base.clone());
    now().ensure_scope(&Scope::Org).await.unwrap();
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let options = Options {
        listener: Some(listener),
        catalog: Some(catalog.clone()),
        index_base: Some(base.clone()),
        token_auth: Some(auth),
        ..Default::default()
    };
    tokio::spawn(serve_with(port, Scope::Org, vec![], options));
    let s = format!("http://127.0.0.1:{port}");
    let create = json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"});
    admin(&s, create).await;
    let scope = Scope::org("acme").unwrap();
    now().ensure_scope(&scope).await.unwrap();
    let alice = id_token(&issuer, "alice@acme.com");
    let ask = async |path: &str, body: Value| -> Value {
        let (status, said) = post(&format!("{s}{path}?org=acme"), &alice, &body).await;
        assert_eq!(status, 200, "{path} {body}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    let ended_with = async |tag: &str, keep: bool| -> String {
        // One conversation each.
        let of = json!({"task": "draft the renewal", "harness": "claude-code", "thread": tag});
        let v = ask("/sessions", of).await;
        let id = v["session_id"].as_str().unwrap().to_string();
        // Its words are its own: a rule most of whose words a kept one has is taken for a repeat of it.
        let rule = format!("always {tag}open {tag}read {tag}close");
        let said = format!("User: {rule}\n\nClaude: done\n\nUser: no, again");
        let part = json!({"session_id": id, "event": {"kind": "stop"}, "conversation_from": 0,
                          "conversation_to": 3, "conversation_so_far": said});
        ask("/advice", part).await;
        memstore::sessions::flush().await.unwrap();
        ask(
            "/sessions/end",
            json!({"session_id": id, "outcome": "sent it", "keep": keep}),
        )
        .await;
        memstore::sessions::flush().await.unwrap();
        id
    };
    let ended = async |tag: &str| ended_with(tag, true).await;
    let forget = async |id: &str| {
        let all = now().current_episodes(&scope).await.unwrap();
        let doc = format!("sessions/{id}/conversation/");
        let of = |e: &&Episode| e.document.as_deref().is_some_and(|d| d.starts_with(&doc));
        let part = all.values().find(of).expect("a part").episode_id.clone();
        ask("/forget", json!({"episode_id": part})).await;
    };
    // The notes kept of rules, once one says `tag`: they are kept one after another, in the background.
    let notes = async |tag: &str| -> String {
        let up = std::time::Instant::now();
        loop {
            let store = now();
            let all = store.current_episodes(&scope).await.unwrap();
            let ids = all.values().filter(|e| e.source.contains(":keep:"));
            let ids = ids.map(|e| e.episode_id.clone()).collect();
            let bodies = store.episode_bodies(&scope, ids).await.unwrap();
            let said = bodies.values().map(|b| String::from_utf8_lossy(b));
            let said = said.collect::<Vec<_>>().join("\n");
            if said.contains(tag) {
                return said;
            }
            assert!(up.elapsed() < Duration::from_secs(30), "no {tag}: {said}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let hour = Duration::from_secs(3600);
    let sweep = async |store: &Store| {
        let signed = |a: &str| format!("mcp:remember_memory:{a}:");
        let swept = memstore::sessions::sweep(store, &scope, None, true, hour, signed);
        Store::refreshing_after(hour, swept).await.unwrap();
        memstore::sessions::flush().await.unwrap();
    };

    let (_kept, gone) = (ended("xrulekept").await, ended("xrulegone").await);
    let stale = now();
    let listed = async || {
        let log = memstore::qa_log::list(&stale, &scope, None);
        let log = Store::refreshing_after(hour, log).await.unwrap();
        let l = log.into_iter().find(|l| l.answer_id == gone);
        !l.expect("listed").episodes.is_empty()
    };
    assert!(listed().await);
    stale.visibility(&scope, memstore::MAIN).await.unwrap();
    forget(&gone).await;
    assert!(listed().await, "the copy is from before the forget");
    let go_on = async {
        let mut n = 0;
        while let Some(go) = calls.recv().await {
            n += 1;
            assert!(n < 2, "the forgotten session was read");
            go.send(()).unwrap();
        }
    };
    tokio::select! { _ = sweep(&stale) => {}, _ = go_on => {} }
    assert!(!notes("xrulekept").await.contains("xrulegone"));

    let late = ended("xrulelate").await;
    let lands = async {
        let go = calls.recv().await.expect("the grader is asked");
        forget(&late).await;
        go.send(()).unwrap();
    };
    let before = now();
    tokio::join!(sweep(&before), lands);
    let mut graded = async || {
        let go_on = async {
            while let Some(go) = calls.recv().await {
                go.send(()).unwrap();
            }
        };
        let last = now();
        tokio::select! { _ = sweep(&last) => {}, _ = go_on => {} }
    };
    // Forgotten once it is graded, before its rule is kept.
    let (at, waits) = (hold.path().join("rules"), hold.path().join("rules.at"));
    std::fs::write(&at, "").unwrap();
    let graded_then = ended("xrulethen").await;
    graded().await;
    let up = std::time::Instant::now();
    while !waits.exists() {
        assert!(up.elapsed() < Duration::from_secs(30), "no rule is kept");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    forget(&graded_then).await;
    std::fs::remove_file(&at).unwrap();
    std::fs::remove_file(&waits).unwrap();
    // Its conversation forgotten whole then.
    std::fs::write(&at, "").unwrap();
    ended("xrulewhole").await;
    graded().await;
    let up = std::time::Instant::now();
    while !waits.exists() {
        assert!(up.elapsed() < Duration::from_secs(30), "no rule is kept");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let of = json!({"app": "claude-code", "session_id": "xrulewhole"});
    assert_eq!(ask("/turns/forget", of).await["forgotten"], true);
    std::fs::remove_file(&at).unwrap();
    // Its person asked that nothing they said be kept.
    ended_with("xruleoff", false).await;
    graded().await;
    // One graded after them, whose note is kept after any of theirs would be.
    ended("xrulelast").await;
    graded().await;
    let said = notes("xrulelast").await;
    for tag in [
        "xrulelate",
        "xrulegone",
        "xrulethen",
        "xrulewhole",
        "xruleoff",
    ] {
        assert!(!said.contains(tag), "{tag}: {said}");
    }

    // A server stopped before it kept them: a later sweep keeps the one read from nothing forgotten by then, once.
    std::fs::remove_file(&waits).unwrap();
    std::fs::write(&at, "stop").unwrap();
    // The next session's opening is shown with a session: the first of these was read from what is forgotten too.
    ended("xruleprior").await;
    let halted = ended("xrulehalt").await;
    ended("xrulestop").await;
    graded().await;
    let up = std::time::Instant::now();
    while !waits.exists() {
        assert!(up.elapsed() < Duration::from_secs(30), "no rule is kept");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Longer than they take to end there.
    tokio::time::sleep(Duration::from_secs(1)).await;
    forget(&halted).await;
    std::fs::remove_file(&at).unwrap();
    graded().await;
    notes("xrulestop").await;
    graded().await;
    ended("xruleend").await;
    graded().await;
    let said = notes("xruleend").await;
    for tag in ["xruleprior", "xrulehalt"] {
        assert!(!said.contains(tag), "{tag}: {said}");
    }
    assert_eq!(said.matches("xrulestopopen").count(), 1, "{said}");
}

/// The reviser's answer: a rule for each session it is shown whose conversation has a word starting `xback`, saying
/// the rest of that word after `xlearned`.
fn learned(prompt: &str) -> String {
    if !prompt.starts_with("You maintain the rule ledger") {
        return "noted".into();
    }
    let rule = |of: &str| {
        let (_, label) = of.split_once("\"session\": \"")?;
        let (label, _) = label.split_once('"')?;
        let (_, said) = of.split_once("xback")?;
        let name: String = said.chars().take_while(|c| c.is_alphanumeric()).collect();
        let text = format!("Always check xlearned{name} first");
        Some(
            json!({"op": "add", "text": text, "section": "always", "status": "hypothesis",
                    "sessions": [label], "because": "one session"}),
        )
    };
    // Each session is an object of its own in the evidence.
    let ops: Vec<Value> = prompt.split("\n    {\n").filter_map(rule).collect();
    json!({"summary": "rules", "ops": ops}).to_string()
}

/// A skill's revision keeps nothing of a session some of whose conversation was forgotten while a model wrote it. One
/// kept already is read by no one once a session it rests on is forgotten, and the next says only what the others show.
#[tokio::test(flavor = "multi_thread")]
async fn a_skills_revision_never_says_what_was_forgotten() {
    use crate::isolation::{ACME_KEY, platform_call, platform_servers};
    use memstore::skill_review as rs;
    use reqwest::Method;
    if !crate::own_process("offboarding::a_skills_revision_never_says_what_was_forgotten") {
        return;
    }
    let url = crate::isolation::chat_stand_in(learned).await;
    let (url, mut calls) = gate(&url).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
    }
    let reviser = memstore::extract::Extractor::from_env().unwrap().unwrap();
    // SAFETY: as above. The server runs with no model.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
        // What is held is written when this says so.
        std::env::set_var("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600");
    }
    let dir = tempfile::tempdir().unwrap();
    let (servers, store) = platform_servers(dir.path(), 1).await;
    let s = servers[0].as_str();
    let user = [
        ("x-memstore-tenant", "t_revised"),
        ("x-memstore-user", "u1"),
    ];
    let ask = async |path: &str, body: Value| -> Value {
        let (status, said) =
            platform_call(s, Method::POST, path, ACME_KEY, &user, Some(&body)).await;
        assert_eq!(status, 200, "{path}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    // A session opened with `task`, that loaded the skill, then says `xback<name>`.
    let begun = async |name: &str, task: &str| -> String {
        let v = ask("/sessions", json!({"task": task})).await;
        let id = v["session_id"].as_str().unwrap().to_string();
        let skill = format!("User: {task}\n\nClaude: on it\n  tool Skill {{\"skill\":\"xrenew\"}}");
        for (from, said) in [
            (0, skill),
            (2, format!("User: xback{name}")),
            (4, "User: fine".into()),
        ] {
            let part = json!({"session_id": id, "event": {"kind": "stop"}, "conversation_from": from,
                              "conversation_to": from + 2, "conversation_so_far": said});
            ask("/advice", part).await;
            memstore::sessions::flush().await.unwrap();
        }
        id
    };
    let ended = async |name: &str| -> String {
        let id = begun(name, "draft the renewal").await;
        ask(
            "/sessions/end",
            json!({"session_id": id, "outcome": "sent"}),
        )
        .await;
        memstore::sessions::flush().await.unwrap();
        id
    };
    let (_stays, during) = (ended("one").await, ended("two").await);
    let (_, body) = platform_call(s, Method::GET, "/tenants/t_revised", ACME_KEY, &[], None).await;
    let org = serde_json::from_str::<Value>(&body).unwrap()["org"].clone();
    let scope = Scope::org(org.as_str().unwrap()).unwrap();
    // The tables as they are now, none held from before.
    let now = || Store::new(store.catalog());
    let key = "repo-skills/acme/api/skills/xrenew/SKILL.md";
    let text = "---\nname: xrenew\ndescription: renewals\n---\nDraft it.\n";
    let doc = crate::advice_versions::doc(key, text);
    let skill = rs::Skill::of_document(key, doc.episode_id.clone(), 1, text.as_bytes()).unwrap();
    now().commit(&scope, "test", &[doc], &[]).await.unwrap();
    let forget = async |id: &str, part: &str| {
        let all = now().current_episodes(&scope).await.unwrap();
        let of = format!("sessions/{id}/conversation/{part}");
        let part = all.values().find(|e| e.document.as_deref() == Some(&of));
        let part = part.expect("a part").episode_id.clone();
        ask("/forget", json!({"episode_id": part})).await;
    };
    let revise = async || {
        let (store, who) = (now(), memstore::skill_dream::engine());
        memstore::skill_dream::revise(&store, &scope, &who, &reviser, &skill, true, false).await
    };
    let (first, second) = ("0000000000-0000000002", "0000000002-0000000004");
    // The revision as its readers are given it.
    let read = async || -> Option<String> {
        let store = now();
        let session = store.pin(&scope, memstore::MAIN).await.unwrap();
        let p = rs::proposal(&session, &store, &skill).await.unwrap()?;
        Some(p["skill_md"].to_string())
    };

    let lands = async {
        let go = calls.recv().await.expect("the reviser is asked");
        forget(&during, second).await;
        go.send(()).unwrap();
        while let Some(go) = calls.recv().await {
            go.send(()).unwrap();
        }
    };
    let done = tokio::select! { d = revise() => d, _ = lands => unreachable!() };
    assert!(done.is_err(), "{done:?}");
    let written = |tag: &str| files_with(dir.path(), tag);
    assert_eq!(written("xlearned"), Vec::<PathBuf>::new());
    assert_eq!(read().await, None);

    let later = ended("three").await;
    tokio::spawn(async move {
        while let Some(go) = calls.recv().await {
            go.send(()).unwrap();
        }
    });
    revise().await.unwrap();
    let said = read().await.expect("a revision");
    assert!(
        said.contains("xlearnedone") && said.contains("xlearnedthree"),
        "the control: {said}"
    );
    assert!(!written("xlearnedthree").is_empty(), "the control");
    assert_eq!(written("xlearnedtwo"), Vec::<PathBuf>::new());
    forget(&later, second).await;
    assert_eq!(read().await, None, "it rests on a session forgotten since");
    revise().await.unwrap();
    let said = read().await.expect("a revision of what is left");
    assert!(
        said.contains("xlearnedone") && !said.contains("xlearnedthree"),
        "{said}"
    );

    // One whose record isn't kept, its org taking no more as it is written: its revision rests on each part of it.
    let bare = begun("bare", "xbackfour").await;
    ask(
        "/sessions/end",
        json!({"session_id": bare, "outcome": "sent"}),
    )
    .await;
    let most = async |most: Value| {
        let (limits, up) = (
            json!({"op": "set_limits", "org": org, "max_episodes": most}),
            Instant::now(),
        );
        let (status, said) =
            post(&format!("{s}/admin"), crate::isolation::ADMIN_KEY, &limits).await;
        assert_eq!(status, 200, "{said}");
        let full = !most.is_null();
        let note = || Episode::new("note:full", uuid::Uuid::new_v4().as_bytes(), &["*"]);
        while now().commit(&scope, "test", &[note()], &[]).await.is_err() != full {
            assert!(up.elapsed() < Duration::from_secs(30), "limits not read");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    most(json!(1)).await;
    memstore::sessions::flush().await.unwrap();
    most(Value::Null).await;
    let all = memstore::sessions::list(&now(), &scope).await.unwrap();
    let row = all.iter().find(|l| l.answer_id == bare).expect("listed");
    assert!(row.episodes.is_empty(), "{:?}", row.episodes);
    let part = row.session.as_ref().unwrap();
    let used = part.ended_at.is_some() && !part.skills.is_empty();
    assert!(used, "not of a use of the skill: {row:?}");
    revise().await.unwrap();
    let said = read().await.expect("a revision");
    assert!(said.contains("xlearnedfour"), "the control: {said}");
    forget(&bare, first).await;
    assert_eq!(read().await, None, "a part of it was forgotten");
    // Its ask was in that part.
    revise().await.unwrap();
    let said = read().await.expect("a revision of what is left");
    assert!(!said.contains("xlearnedfour"), "{said}");
}

/// What the reviser was asked since a test last cleared it ([`shown_and_learned`]).
static SHOWN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(vec![]);

/// [`learned`], each prompt kept in [`SHOWN`].
fn shown_and_learned(prompt: &str) -> String {
    SHOWN.lock().unwrap().push(prompt.into());
    learned(prompt)
}

/// An admin's request for a skill's review, under way when another server takes a forget: the model is shown nothing of
/// what was forgotten, though the request read the memory before it. The session beside it is shown.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_under_way_shows_no_model_what_was_forgotten() {
    if !crate::own_process("offboarding::a_review_under_way_shows_no_model_what_was_forgotten") {
        return;
    }
    let url = crate::isolation::chat_stand_in(shown_and_learned).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_ADVICE_ROUTE", "off"),
            ("AMPUP_MEMORY_COMPILE", "off"),
            ("AMPUP_MEMORY_DREAM", "off"),
            ("AMPUP_MEMORY_DECIDE", "off"),
            ("AMPUP_MEMORY_MODEL_CACHE", "off"),
            ("AMPUP_MEMORY_SESSION_SWEEP_SECS", "36000"),
            ("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600"),
            // No table is loaded again behind a read.
            ("AMPUP_MEMORY_MAX_STALENESS_MS", "600000"),
            ("AMPUP_MEMORY_LLM", "openai"),
            ("AMPUP_MEMORY_LLM_URL", &url),
            ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let held = Arc::new(DemoteMidForget {
        aside: Default::default(),
        inner: catalog.clone(),
        store: Store::new(catalog.clone()),
        armed: Default::default(),
        rewrite: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        refuses: Default::default(),
        holds: Default::default(),
        stalls: Default::default(),
        dropped: Default::default(),
        resends: Default::default(),
        made: Default::default(),
        late: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    });
    let now = || Store::new(catalog.clone());
    now().ensure_scope(&Scope::Org).await.unwrap();
    let serve = async |catalog: Arc<dyn Catalog>, index: &str| -> String {
        let oidc = OidcConfig::discover(&issuer, vec![CLIENT_ID.into()]).await;
        let auth = TokenAuth::new(Some(&keys.to_string()), None)
            .unwrap()
            .allow_local_issuers()
            .with_oidc(oidc.unwrap());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let options = Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(dir.path().join(index).display().to_string()),
            token_auth: Some(auth),
            ..Default::default()
        };
        tokio::spawn(serve_with(port, Scope::Org, vec![], options));
        format!("http://127.0.0.1:{port}")
    };
    let one = serve(held.clone(), "one").await;
    let create = json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"});
    admin(&one, create).await;
    let scope = Scope::org("acme").unwrap();
    now().ensure_scope(&scope).await.unwrap();
    let alice = id_token(&issuer, "alice@acme.com");
    let ask = async |s: &str, path: &str, body: Value| -> Value {
        let (status, said) = post(&format!("{s}{path}?org=acme"), &alice, &body).await;
        assert_eq!(status, 200, "{path} {body}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    let key = "repo-skills/acme/api/skills/xrenew/SKILL.md";
    let text = "---\nname: xrenew\ndescription: renewals\n---\nDraft it.\n";
    let doc = crate::advice_versions::doc(key, text);
    now().commit(&scope, "test", &[doc], &[]).await.unwrap();
    let mut ids = vec![];
    for name in ["one", "two"] {
        let task = json!({"task": format!("draft the renewal xask{name}")});
        let v = ask(&one, "/sessions", task).await;
        let id = v["session_id"].as_str().unwrap().to_string();
        let said = format!(
            "User: draft the renewal xask{name}\n\nClaude: on it\n  tool Skill {{\"skill\":\"xrenew\"}}\n\nUser: no, xback{name}"
        );
        let part = json!({"session_id": id, "event": {"kind": "stop"}, "conversation_from": 0,
                          "conversation_to": 3, "conversation_so_far": said});
        ask(&one, "/advice", part).await;
        memstore::sessions::flush().await.unwrap();
        let end = json!({"session_id": id, "outcome": "sent"});
        ask(&one, "/sessions/end", end).await;
        memstore::sessions::flush().await.unwrap();
        ids.push(id);
    }
    // Read here as it stands before the forget: what a request made now begins with.
    let page = ask(&one, "/skills/review", json!({"op": "get", "skill": key})).await;
    assert!(ids.iter().all(|i| page.to_string().contains(i)), "{page}");
    let two = serve(catalog.clone(), "two").await;
    let up = std::time::Instant::now();
    while reqwest::get(&two).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (said, reading) = tokio::sync::oneshot::channel();
    let (go, told) = tokio::sync::oneshot::channel();
    *held.waits.lock().unwrap() = Some((memstore::LEDGER, said, told));
    let (at, body) = (
        format!("{one}/skills/review?org=acme"),
        json!({"op": "review", "skill": key}),
    );
    let review = post(&at, &alice, &body);
    let lands = async {
        // The request has read the memory, and reads the sessions for the model next.
        reading.await.unwrap();
        let all = now().current_episodes(&scope).await.unwrap();
        let of = format!("sessions/{}/conversation/", ids[1]);
        let of = |e: &&Episode| e.document.as_deref().is_some_and(|d| d.starts_with(&of));
        let part = all.values().find(of).expect("a part").episode_id.clone();
        ask(&two, "/forget", json!({"episode_id": part})).await;
        SHOWN.lock().unwrap().clear();
        go.send(()).unwrap();
    };
    let ((status, said), ()) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(review, lands)
    })
    .await
    .expect("the review reads the sessions as they are now");
    let shown = SHOWN.lock().unwrap().join("\n");
    assert!(
        shown.contains("xaskone") && shown.contains("xbackone"),
        "{shown}"
    );
    assert!(
        !shown.contains("xasktwo") && !shown.contains("xbacktwo"),
        "{shown}"
    );
    assert_eq!(status, 200, "{said}");
}

/// Forgetting a part of a session's conversation takes its author's own records of that session with it, every one
/// written as it ended, and the facts drawn from them. A record of another session, or someone else's, stays. The
/// session stays listed by a row that says nothing of what its record said, and one that went on after an idle end
/// goes on; no other row of it, whoever writes one, brings back what was taken.
#[tokio::test(flavor = "multi_thread")]
async fn forgetting_a_part_of_a_conversation_takes_the_sessions_record() {
    use crate::isolation::{ACME_KEY, ADMIN_KEY, platform_call, platform_servers};
    use reqwest::Method;
    if !crate::own_process(
        "offboarding::forgetting_a_part_of_a_conversation_takes_the_sessions_record",
    ) {
        return;
    }
    // The model that judges a session, for this test's own sweep alone: the server runs with none.
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    let url = crate::advice_versions::model(seen.clone()).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let judge = memstore::extract::Extractor::from_env().unwrap().unwrap();
    // The same model, each of whose calls waits for this test to let it go on ([`gate`]).
    let (gated, mut calls) = gate(&url).await;
    // SAFETY: as above.
    unsafe { std::env::set_var("AMPUP_MEMORY_LLM_URL", &gated) };
    let slow = memstore::extract::Extractor::from_env().unwrap().unwrap();
    // The models the topic labels, the served-facts check and the skill dream ask, each prompt recorded.
    let asked = Arc::new(std::sync::Mutex::new(vec![]));
    let port = crate::advice_reads::router(asked.clone()).await;
    // SAFETY: as above.
    unsafe {
        std::env::set_var(
            "AMPUP_MEMORY_LLM_URL",
            format!("http://127.0.0.1:{port}/v1"),
        );
        std::env::set_var("AMPUP_MEMORY_DECIDE", "openrouter");
        std::env::set_var(
            "AMPUP_MEMORY_DECIDE_URL",
            format!("http://127.0.0.1:{port}/v1/decisions"),
        );
        std::env::set_var("AMPUP_MEMORY_DECIDE_KEY", "stand-in");
    }
    let reviser = memstore::extract::Extractor::from_env().unwrap().unwrap();
    let decider = memstore::decide::Decider::from_env().unwrap().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let log = tempfile::tempdir().unwrap();
    // SAFETY: as above.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
        std::env::set_var("AMPUP_MEMORY_GRADE", "off");
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", log.path());
        std::env::set_var("AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS", "0");
        // What is held is written when this says so.
        std::env::set_var("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600");
    }
    let (servers, store) = platform_servers(dir.path(), 1).await;
    let s = servers[0].as_str();
    let user = [("x-memstore-tenant", "t_ended"), ("x-memstore-user", "u1")];
    let ask = async |path: &str, body: Value| -> Value {
        let (status, said) =
            platform_call(s, Method::POST, path, ACME_KEY, &user, Some(&body)).await;
        assert_eq!(status, 200, "{path}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    // Each request says what it replaces, which only the server does: it changes nothing.
    let start = async |task: &str| -> String {
        let new = json!({"task": task, "context": task, "replaces": ["xcrafted"]});
        let v = ask("/sessions", new).await;
        v["session_id"].as_str().unwrap().to_string()
    };
    let stop = async |id: &str, from: u64, said: &str| {
        let part = json!({"session_id": id, "event": {"kind": "stop"}, "replaces": ["xcrafted"], "conversation_from": from,
                          "conversation_to": from + 2, "conversation_so_far": format!("User: {said}")});
        ask("/advice", part).await;
        memstore::sessions::flush().await.unwrap();
    };
    let end = async |id: &str, outcome: &str| {
        ask(
            "/sessions/end",
            json!({"session_id": id, "outcome": outcome, "replaces": ["xcrafted"]}),
        )
        .await;
        memstore::sessions::flush().await.unwrap();
    };
    // One that went idle, whose record was written then, and went on.
    let live = start("xendbacklive is the ask").await;
    stop(&live, 0, "xendstayslive").await;
    stop(&live, 2, "xendbacklive is the ask").await;
    let (_, body) = platform_call(s, Method::GET, "/tenants/t_ended", ACME_KEY, &[], None).await;
    let org = serde_json::from_str::<Value>(&body).unwrap()["org"]
        .as_str()
        .unwrap_or_else(|| panic!("{body}"))
        .to_string();
    let scope = Scope::org(&org).unwrap();
    // Its model calls are logged, from before any is made.
    let change = json!({"op": "set_settings", "org": org, "settings": {"train_log": true}});
    let (status, said) = post(&format!("{s}/admin"), ADMIN_KEY, &change).await;
    assert_eq!(status, 200, "{said}");
    let logs = memstore::people::directory::Directory::fresh(&store).await;
    memstore::extract::train_log::follow(logs.unwrap());
    // The kinds of task a session may be labelled with.
    let map = json!({"categories": {"deals": {"description": "deals", "situations": {
            "renewal": {"when": "a renewal is drafted", "skills": []}}}},
        "assign": {}, "notes": {}, "acl": ["*"], "linked": "", "written": {}});
    let map = crate::advice_versions::doc("advice/map", &map.to_string());
    store.commit(&scope, "test", &[map], &[]).await.unwrap();
    // The tables as another server reads them now, and its list of the sessions: every later read of them there takes
    // that copy, however old, unless what reads asks for the tables as they are.
    let hour = Duration::from_secs(3600);
    let copy = async || {
        let old = Store::new(store.catalog());
        let list = memstore::qa_log::list(&old, &scope, None).await.unwrap();
        old.visibility(&scope, memstore::MAIN).await.unwrap();
        (old, list)
    };
    memstore::sessions::sweep(&store, &scope, None, false, Duration::ZERO, |a| {
        format!("mcp:remember_memory:{a}:")
    })
    .await
    .unwrap();
    memstore::sessions::flush().await.unwrap();
    // While it is ended: one that waits for a topic, beside one that keeps its ask.
    end(&start("xendstaysasked").await, "sent it").await;
    let (labels, idle_then) = copy().await;
    stop(&live, 4, "xendafterlive").await;
    let mut sessions = vec![];
    for n in ["one", "two"] {
        let id = start("draft the renewal").await;
        let skill = "Claude: on it\n  tool Skill {\"skill\":\"xrenew\"}";
        stop(&id, 0, &format!("xendstays{n}\n\n{skill}")).await;
        stop(&id, 2, &format!("xendback{n}")).await;
        end(&id, &format!("sent it, as xendback{n} said")).await;
        sessions.push(id);
    }
    // The tables as they are now, none held from before.
    let now = || Store::new(store.catalog());
    let all = now().current_episodes(&scope).await.unwrap();
    let of = |tail: String| -> Episode {
        let found = all.values().find(|e| e.source.ends_with(&tail));
        found
            .unwrap_or_else(|| panic!("no episode of {tail}"))
            .clone()
    };
    let [first, other] = [0, 1].map(|i| of(format!(":memstore:session:{}", sessions[i])));
    let part = |id: &str, from_to: &str| {
        let doc = format!("sessions/{id}/conversation/{from_to}");
        let found = all
            .values()
            .find(|e| e.document.as_deref() == Some(doc.as_str()));
        found
            .unwrap_or_else(|| panic!("no {doc}"))
            .episode_id
            .clone()
    };
    let (stays, back) = (
        part(&sessions[0], "0000000000-0000000002"),
        part(&sessions[0], "0000000002-0000000004"),
    );
    // One from an earlier end of the same session, and one another person wrote under its id.
    let acl: Vec<&str> = first.acl.iter().map(String::as_str).collect();
    let earlier = Episode::sourced(&first.source, b"User: xendbackearlier", &acl);
    let theirs = format!("mcp:remember_memory:u2:memstore:session:{}", sessions[0]);
    let theirs = Episode::sourced(&theirs, b"User: xendtheirs", &acl);
    let facts = [
        Fact::new("deal:xended", "owner", "xendfact").from_episodes(&[&first]),
        Fact::new("deal:xother", "owner", "xotherfact").from_episodes(&[&other]),
    ];
    now()
        .commit(&scope, "test", &[earlier.clone(), theirs.clone()], &facts)
        .await
        .unwrap();
    let who = first.acl[0].strip_prefix("user:").expect("a person's own");
    let who = memstore::Principal::new(who, &[]);
    // Another server's copy of the tables, read before the forget: every later read of it here takes that copy, however
    // old, unless what reads asks for the tables as they are.
    let stale = now();
    let held = async |id: &str| -> Vec<String> {
        let list = memstore::qa_log::list(&stale, &scope, None);
        let list = Store::refreshing_after(Duration::from_secs(3600), list).await;
        let l = list.unwrap().into_iter().find(|l| l.answer_id == id);
        l.expect("listed").episodes.to_vec()
    };
    let sweep_by = async |by: &Store, judge: &memstore::extract::Extractor| {
        let hour = Duration::from_secs(3600);
        let signed = |a: &str| format!("mcp:remember_memory:{a}:");
        let swept = memstore::sessions::sweep(by, &scope, Some(judge), true, hour, signed);
        Store::refreshing_after(hour, swept).await.unwrap();
        memstore::sessions::flush().await.unwrap();
    };
    assert_eq!(held(&sessions[0]).await, [first.episode_id.as_str()]);
    stale.visibility(&scope, memstore::MAIN).await.unwrap();
    let known = async || -> Vec<String> {
        let facts = now().read(&scope, &who, None).await.unwrap();
        let mut values: Vec<String> = facts.iter().map(|f| f.value.to_string()).collect();
        values.sort();
        values
    };
    assert_eq!(known().await, ["xendfact", "xotherfact"]);
    let ((checks, before), (dreams, _)) = (copy().await, copy().await);
    ask("/forget", json!({"episode_id": back})).await;
    let vis = now()
        .fresh_visibility(&scope, memstore::MAIN)
        .await
        .unwrap();
    for (id, gone, what) in [
        (&back, true, "the part"),
        (&first.episode_id, true, "the session's record"),
        (&earlier.episode_id, true, "its record of an earlier end"),
        (&stays, false, "the other part"),
        (&other.episode_id, false, "another session's record"),
        (&theirs.episode_id, false, "someone else's"),
    ] {
        assert_eq!(vis.is_forgotten(id), gone, "{what}");
    }
    assert_eq!(known().await, ["xotherfact"]);

    // Its session is listed still, with nothing its record said: its outcome quoted what was forgotten.
    memstore::sessions::flush().await.unwrap();
    let row = async |id: &str| {
        let log = memstore::qa_log::list(&now(), &scope, None).await.unwrap();
        let listed = log.into_iter().find(|l| l.answer_id == id);
        let alone = memstore::qa_log::list_ids(&now(), &scope, &[id]).await;
        assert_eq!(listed, alone.unwrap().into_iter().next(), "{id}");
        listed.unwrap_or_else(|| panic!("{id} is not listed"))
    };
    let page = async |id: &str| -> String {
        let page = json!({"op": "conversation", "org": org, "id": id, "full": true});
        let (status, said) = post(&format!("{s}/admin"), ADMIN_KEY, &page).await;
        assert_eq!(status, 200, "{id}: {said}");
        said
    };
    let kept = row(&sessions[0]).await;
    assert_eq!(&*kept.question, "draft the renewal");
    assert!(kept.answer.is_none() && kept.session.as_ref().unwrap().ended_at.is_some());
    let said = page(&sessions[0]).await;
    assert!(
        said.contains("draft the renewal") && !said.contains("xendback"),
        "{said}"
    );
    assert!(row(&sessions[1]).await.answer.is_some());

    // The one that went on goes on, without the ask that was forgotten, and its end is written from what is left.
    let idle = now().current_episodes(&scope).await.unwrap();
    let idle = idle
        .into_values()
        .find(|e| e.source.ends_with(&format!(":memstore:session:{live}")))
        .expect("the record of its idle end")
        .episode_id;
    let back = part(&live, "0000000002-0000000004");
    ask("/forget", json!({"episode_id": back})).await;
    stop(&live, 6, "xendlaterlive").await;
    let l = row(&live).await;
    assert!(
        l.question.is_empty() && l.session.as_ref().unwrap().ended_at.is_none(),
        "{l:?}"
    );
    end(&live, "sent it").await;
    let l = row(&live).await;
    let bodies = now().episode_bodies(&scope, l.episodes.to_vec()).await;
    let record = String::from_utf8(bodies.unwrap().remove(&l.episodes[0]).unwrap()).unwrap();
    for (tag, there) in [
        ("xendstayslive", true),
        ("xendafterlive", true),
        ("xendlaterlive", true),
        ("xendback", false),
    ] {
        assert_eq!(record.contains(tag), there, "{tag}: {record}");
    }
    assert!(l.episodes[0] != idle && !page(&live).await.contains("xendback"));

    // What else shows a model a session, on a server whose tables are from before the forget: the topic labels its ask,
    // the served-facts check its transcript, and the skill dream both.
    let took = |tags: [&str; 2], what: &str| {
        let said = std::mem::take(&mut *asked.lock().unwrap()).join("\n");
        assert!(said.contains(tags[0]), "{what}, the control: {said}");
        assert!(!said.contains(tags[1]), "{what}: {said}");
    };
    let label = memstore::session_topics::label(&labels, &scope, &decider, &idle_then, 100, false);
    Store::refreshing_after(hour, label).await.unwrap();
    took(["xendstaysasked", "xendbacklive"], "a topic");
    for id in &sessions {
        let l = before.iter().find(|l| l.answer_id == *id).unwrap();
        let mut l = memstore::qa_log::Logged::clone(l);
        l.session.as_mut().unwrap().ended_at = Some(i64::MAX);
        memstore::served_checks::note(&scope, &l.asker, &[facts[1].fact_id.clone()]);
        let check = memstore::served_checks::check(&checks, &scope, &decider, &l, i64::MIN);
        Store::refreshing_after(hour, check).await.unwrap();
    }
    took(["xendbacktwo", "xendbackone"], "a check of served facts");
    let skill = b"---\nname: xrenew\ndescription: renewals\n---\nDraft it.\n";
    let skill = memstore::skill_review::Skill::of_document(
        "repo-skills/acme/api/skills/xrenew/SKILL.md",
        "xrenew".into(),
        1,
        skill,
    );
    let (skill, reads) = (skill.unwrap(), memstore::skill_dream::engine());
    let dream =
        memstore::skill_dream::revise(&dreams, &scope, &reads, &reviser, &skill, true, true);
    // The stand-in's answer revises nothing.
    let _ = Store::refreshing_after(hour, dream).await;
    took(["xendbacktwo", "xendbackone"], "a skill's revision");

    // The sweep judges the sessions that ended, and writes the record of the one that has none from what is left: a
    // server whose tables are from before the forget too, which lists the session with the record that went.
    assert!(row(&sessions[0]).await.episodes.is_empty());
    assert_eq!(held(&sessions[0]).await, [first.episode_id.as_str()]);
    sweep_by(&stale, &judge).await;
    let read = seen.lock().unwrap().join("\n");
    assert!(
        !read.contains("xendbackone") && !read.contains("xendbacklive"),
        "{read}"
    );
    let l = row(&sessions[0]).await;
    assert!(l.session.as_ref().unwrap().verdicts.is_some(), "{l:?}");
    let bodies = now().episode_bodies(&scope, l.episodes.to_vec()).await;
    let record = String::from_utf8(bodies.unwrap().remove(&l.episodes[0]).unwrap()).unwrap();
    assert!(
        record.contains("xendstaysone") && !record.contains("xendback"),
        "{record}"
    );
    // The server reads what the sweep wrote a moment later.
    let up = std::time::Instant::now();
    loop {
        let said = page(&sessions[0]).await;
        assert!(!said.contains("xendback"), "{said}");
        if said.contains("xendstaysone") {
            break;
        }
        assert!(up.elapsed() < Duration::from_secs(30), "{said}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let logged = |tag: &str| !files_with(log.path(), tag).is_empty();
    for tag in ["xendstaysone", "xendbacktwo"] {
        assert!(
            read.contains(tag) && logged(tag),
            "the control, {tag}: {read}"
        );
    }
    // Each ended by now is judged, so the judge is next asked of the one below alone.
    sweep_by(&now(), &judge).await;

    // One forgotten while the judge reads it: nothing is kept of what the judge said, nor of what it was asked.
    let id = start("draft the renewal").await;
    stop(&id, 0, "xendstaysthree").await;
    stop(&id, 2, "xendbackthree").await;
    end(&id, "sent it").await;
    let all = now().current_episodes(&scope).await.unwrap();
    let third = |from_to: &str| {
        let doc = format!("sessions/{id}/conversation/{from_to}");
        let mut found = all.values();
        let found = found.find(|e| e.document.as_deref() == Some(doc.as_str()));
        found.expect("a part").episode_id.clone()
    };
    let forgets = async {
        let go = calls.recv().await.expect("the judge is asked");
        ask(
            "/forget",
            json!({"episode_id": third("0000000002-0000000004")}),
        )
        .await;
        go.send(()).unwrap();
    };
    // Its tables are read before the forget, and list the session.
    let before = now();
    tokio::join!(sweep_by(&before, &slow), forgets);
    let read = seen.lock().unwrap().join("\n");
    assert!(read.contains("xendbackthree"), "the control: {read}");
    let l = row(&id).await;
    assert!(
        l.episodes.is_empty() && l.session.as_ref().unwrap().verdicts.is_none(),
        "{l:?}"
    );
    assert!(!logged("xendbackthree") && logged("xendbacktwo"));
    // Judged later on what is left; what the log keeps of that goes as more of it is forgotten.
    sweep_by(&now(), &judge).await;
    assert!(row(&id).await.session.as_ref().unwrap().verdicts.is_some());
    assert!(logged("xendstaysthree"), "the control");
    ask(
        "/forget",
        json!({"episode_id": third("0000000000-0000000002")}),
    )
    .await;
    assert!(!logged("xendstaysthree") && logged("xendbacktwo"));
    // No request said what a row replaces.
    for (id, some) in [(&sessions[0], true), (&live, true), (&sessions[1], false)] {
        let l = row(id).await;
        let replaces = &l.session.as_ref().unwrap().replaces;
        assert!(
            !replaces.is_empty() == some && !replaces.iter().any(|e| e == "xcrafted"),
            "{l:?}"
        );
    }

    // Rows as a server might write them, each ended by its agent as the session's own is. Only one of the session's
    // own, that replaces every record taken, is read.
    let craft = async |id: &str, asker: &str, says: &str, of: &str, replaces: &str| {
        let text = |t: &str| -> arrow_array::ArrayRef {
            Arc::new(arrow_array::StringArray::from(vec![t.to_string()]))
        };
        let at = |t: i64| memstore::ts([Some(t)]);
        let (store, commit) = (now(), uuid::Uuid::new_v4().to_string());
        let ns = scope.namespace();
        let table = store.write_target(&ns, memstore::QA_LOG).await.unwrap();
        let columns = vec![
            ("commit_id", text(&commit)),
            ("answer_id", text(id)),
            ("asker", text(asker)),
            ("question", text(says)),
            ("cited", text("")),
            ("episodes", text(of)),
            ("asked_at", at(1)),
            ("recorded_at", at(chrono::Utc::now().timestamp_micros())),
            ("kind", text("session")),
            ("ended_at", at(chrono::Utc::now().timestamp_micros())),
            ("ended_by", text("agent")),
            ("replaces", text(replaces)),
            ("name", text(&format!("{says}, by name"))),
        ];
        let catalog = store.catalog();
        memstore::appended(&*catalog, &table, columns, memstore::OnConflict::Recommit)
            .await
            .unwrap();
        store
            .append_ledger(&commit, &scope, memstore::MAIN, "test", &|l| {
                Ok(l.heads(memstore::MAIN))
            })
            .await
            .unwrap();
    };
    let (one, two) = (sessions[0].as_str(), sessions[1].as_str());
    let kept = row(one).await;
    let all = kept.session.as_ref().unwrap().replaces.join(",");
    let (mine, record) = (kept.asker.as_str(), first.episode_id.as_str());
    // A server that has read the log before: it reads each new row after those, where one that starts reads them in
    // any order.
    let running = now();
    let later = async |id: &str| {
        let main = running.fresh_visibility(&scope, memstore::MAIN).await;
        main.unwrap();
        running.invalidate(&scope.namespace(), memstore::QA_LOG);
        let log = memstore::qa_log::list(&running, &scope, None).await;
        let l = log.unwrap().into_iter().find(|l| l.answer_id == id);
        l.unwrap_or_else(|| panic!("{id} is not listed"))
    };
    assert_eq!(later(one).await, kept);
    for (id, asker, says, of, replaces) in [
        (one, "mallory", "xcraft another person's", "", all.as_str()),
        (one, mine, "xcraft one from before the forget", "", ""),
        (one, mine, "xcraft one of the two records", "", record),
        (one, mine, "xcraft the record again", record, &all),
        (
            two,
            "mallory",
            "xcraft another's, not forgotten",
            "",
            record,
        ),
    ] {
        craft(id, asker, says, of, replaces).await;
        for l in [row(id).await, later(id).await] {
            assert!(!l.question.contains("xcraft") && l.asker == mine, "{says}");
        }
    }
    assert!(!page(one).await.contains("xcraft"));
    craft(one, mine, "xcraft its own", "", &all).await;
    for l in [row(one).await, later(one).await] {
        assert_eq!(&*l.question, "xcraft its own", "the control");
    }

    // A purge leaves the sessions listed by the rows that stand, and takes the others: first one of something else.
    let stand = [one, &live].map(String::from);
    let before = [row(&stand[0]).await, row(&stand[1]).await];
    let purge = async |ids: &[&String]| {
        let of = |id: &&String| memstore::AclTarget::Episode(id.to_string());
        let targets: Vec<_> = ids.iter().map(of).collect();
        now().retract_all(&scope, "test", &targets).await.unwrap();
        let purged = now().purge_retracted_in(&scope.namespace()).await.unwrap();
        assert_eq!(purged.episodes, ids.len());
        assert_eq!([row(&stand[0]).await, row(&stand[1]).await], before);
        assert!(row(two).await.answer.is_some(), "another session");
    };
    let rows = [
        "xcraft another person's, by name",
        "xcraft one from before the forget, by name",
        "xcraft one of the two records, by name",
        "xcraft the record again, by name",
    ];
    for tag in rows {
        assert!(!files_with(dir.path(), tag).is_empty(), "{tag} is stored");
    }
    purge(&[&theirs.episode_id]).await;
    for tag in rows {
        let left = files_with(dir.path(), tag);
        assert!(left.is_empty(), "{tag} is in {left:?}");
    }
    // Then what was forgotten: no file holds the ask, the outcome or the conversation it was in.
    let forgot = [
        &part(one, "0000000002-0000000004"),
        &part(&live, "0000000002-0000000004"),
        &first.episode_id,
        &earlier.episode_id,
        &idle,
    ];
    let said = ["xendbackone", "xendbacklive", "xendbackearlier"];
    for tag in said {
        assert!(!files_with(dir.path(), tag).is_empty(), "{tag} is stored");
    }
    purge(&forgot).await;
    for tag in said {
        let left = files_with(dir.path(), tag);
        assert!(left.is_empty(), "{tag} is in {left:?}");
    }
}

/// A request [`openrouter_stand_in`] was sent for the model that reads runs, answered once told to go on.
type RunRead = (String, tokio::sync::oneshot::Sender<()>);

/// A stand-in for OpenRouter behind a proxy of this test's: the proxy's address, and what the model that reads runs is
/// sent. That model says every session went well; a chat model says nothing. Its certificate is written to `cert`.
async fn openrouter_stand_in(
    cert: &Path,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<RunRead>) {
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls;
    // A request's head and body.
    async fn request(conn: &mut (impl AsyncRead + Unpin)) -> Option<(String, String)> {
        let (mut buf, mut chunk) = (vec![], [0u8; 8192]);
        loop {
            let n = conn.read(&mut chunk).await.ok().filter(|n| *n > 0)?;
            buf.extend_from_slice(&chunk[..n]);
            let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..i]).to_string();
            let len = head.lines().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().unwrap())
            });
            let end = i + 4 + len.unwrap_or(0);
            if buf.len() >= end {
                return Some((head, String::from_utf8_lossy(&buf[i + 4..end]).into()));
            }
        }
    }
    let own = rcgen::generate_simple_self_signed(vec!["openrouter.ai".to_string()]).unwrap();
    std::fs::write(cert, own.cert.pem()).unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(own.signing_key.serialize_der());
    // What the engine itself uses (the front's listener says why).
    #[allow(deprecated)]
    let ring = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(ring)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![own.cert.der().clone()], key.into())
        .unwrap();
    let tls = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let here = format!("http://{}", listener.local_addr().unwrap());
    let (asked, reads) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let (tls, asked) = (tls.clone(), asked.clone());
            tokio::spawn(async move {
                // Nothing is sent on from here, whatever address is asked for.
                request(&mut conn).await?;
                conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.ok()?;
                let mut conn = tls.accept(conn).await.ok()?;
                let (head, body) = request(&mut conn).await?;
                let said = if head.starts_with("POST /api/v1/decisions ") {
                    let (go, told) = tokio::sync::oneshot::channel();
                    asked.send((body, go)).ok()?;
                    let _ = told.await;
                    json!({"answers": {"outcome": {"type": "choice", "choice": "succeeded", "confidence": 0.9}}})
                } else if head.contains("/decisions ") {
                    json!({"answers": {}})
                } else {
                    json!({"choices": [{"message": {"role": "assistant", "content": "{}"}, "finish_reason": "stop"}]})
                };
                let said = said.to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    said.len()
                );
                conn.write_all(format!("{head}{said}").as_bytes())
                    .await
                    .ok()?;
                conn.shutdown().await.ok()
            });
        }
    });
    (here, reads)
}

/// An org whose sessions the model that reads runs judges: a server whose tables are from before a forget another
/// server took shows it nothing of what was forgotten, and where the forget lands while it reads, its verdict isn't
/// kept, nor what it was asked.
#[tokio::test(flavor = "multi_thread")]
async fn the_model_that_reads_runs_is_shown_nothing_forgotten() {
    use crate::isolation::{ACME_KEY, ADMIN_KEY, platform_call, platform_servers};
    use memstore::extract::{Extractor, train_log};
    use reqwest::Method;
    if !crate::own_process("offboarding::the_model_that_reads_runs_is_shown_nothing_forgotten") {
        return;
    }
    let (dir, log) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cert = log.path().join("openrouter.pem");
    let (proxy, mut reads) = openrouter_stand_in(&cert).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        for (k, v) in [
            // The model is asked at OpenRouter's own address alone: here, by way of the stand-in.
            ("HTTPS_PROXY", proxy.as_str()),
            ("NO_PROXY", ""),
            ("SSL_CERT_FILE", cert.to_str().unwrap()),
            ("AMPUP_MEMORY_LLM", "openrouter"),
            ("AMPUP_MEMORY_LLM_KEY", "stand-in"),
            ("AMPUP_MEMORY_ADVICE_ROUTE", "off"),
            ("AMPUP_MEMORY_COMPILE", "off"),
            ("AMPUP_MEMORY_DREAM", "off"),
            ("AMPUP_MEMORY_MODEL_CACHE", "off"),
            ("AMPUP_MEMORY_TRAIN_LOG", log.path().to_str().unwrap()),
            ("AMPUP_MEMORY_SESSION_SWEEP_SECS", "36000"),
            ("AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS", "0"),
            // What is held is written when this says so.
            ("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600"),
        ] {
            std::env::set_var(k, v);
        }
        for k in ["_LLM_URL", "_EXTRACT", "_DECIDE", "_DECIDE_URL"] {
            std::env::remove_var(format!("AMPUP_MEMORY{k}"));
        }
    }
    let (servers, store) = platform_servers(dir.path(), 2).await;
    let user = [("x-memstore-tenant", "t_runs"), ("x-memstore-user", "u1")];
    let ask = async |s: &str, path: &str, body: Value| -> Value {
        let (status, said) =
            platform_call(s, Method::POST, path, ACME_KEY, &user, Some(&body)).await;
        assert_eq!(status, 200, "{path}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    let one = servers[0].as_str();
    // A session whose opening ask is in the first part of its conversation. It says two things after that: one left
    // with a single request waits for its person's next.
    let opened = async |name: &str| -> String {
        let task = format!("draft the renewal xrunback{name}");
        let v = ask(one, "/sessions", json!({"task": task})).await;
        let id = v["session_id"].as_str().unwrap().to_string();
        for (from, said) in [
            (0, task),
            (2, format!("xrunstays{name}")),
            (4, "thanks".into()),
        ] {
            let part = json!({"session_id": id, "event": {"kind": "stop"}, "conversation_from": from,
                              "conversation_to": from + 2, "conversation_so_far": format!("User: {said}\n\nClaude: done")});
            ask(one, "/advice", part).await;
            memstore::sessions::flush().await.unwrap();
        }
        id
    };
    let ended = async |name: &str| -> String {
        let id = opened(name).await;
        let end = json!({"session_id": id, "outcome": "sent"});
        ask(one, "/sessions/end", end).await;
        memstore::sessions::flush().await.unwrap();
        id
    };
    ask(one, "/sessions", json!({"task": "hello"})).await;
    let tenant = platform_call(one, Method::GET, "/tenants/t_runs", ACME_KEY, &[], None).await;
    let org = serde_json::from_str::<Value>(&tenant.1).unwrap()["org"].clone();
    let settings = json!({"judge_model": "langchain/raven-1", "train_log": true});
    let change = json!({"op": "set_settings", "org": org, "settings": settings});
    let (status, said) = post(&format!("{one}/admin"), ADMIN_KEY, &change).await;
    assert_eq!(status, 200, "{said}");
    let scope = Scope::org(org.as_str().unwrap()).unwrap();
    // The tables as they are now, none held from before.
    let now = || Store::new(store.catalog());
    let set = memstore::people::directory::Directory::fresh(&store).await;
    let set = set.unwrap();
    let judge = Extractor::judge_from_env().unwrap().expect("a judge");
    let judge = judge.scoped(Some(&set), &scope, |s| s.judge_model.as_ref());
    train_log::follow(set);

    let hour = Duration::from_secs(3600);
    let sweep = async |by: &Store| {
        let signed = |a: &str| format!("mcp:remember_memory:{a}:");
        let swept = memstore::sessions::sweep(by, &scope, Some(&judge), true, hour, signed);
        Store::refreshing_after(hour, swept).await.unwrap();
        memstore::sessions::flush().await.unwrap();
    };
    let forget = async |id: &str| {
        let all = now().current_episodes(&scope).await.unwrap();
        let of = format!("sessions/{id}/conversation/0000000000-0000000002");
        let part = all.values().find(|e| e.document.as_deref() == Some(&of));
        let part = part.expect("a part").episode_id.clone();
        // Waits until the other server's copy of the answer log has the session's last row: it lists what is left of
        // the session by the row it holds. A forget by an older copy is a test of its own.
        let page = json!({"op": "conversation", "org": org, "id": id, "full": true});
        let up = std::time::Instant::now();
        loop {
            let (_, said) = post(&format!("{}/admin", servers[1]), ADMIN_KEY, &page).await;
            if said.contains("thanks") {
                break;
            }
            assert!(up.elapsed() < Duration::from_secs(30), "{said}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        ask(&servers[1], "/forget", json!({"episode_id": part})).await;
    };
    let verdicts = async |id: &str| -> Option<Value> {
        let log = memstore::qa_log::list(&now(), &scope, None).await.unwrap();
        let l = log.into_iter().find(|l| l.answer_id == id);
        let l = l.expect("listed");
        let v = l.session.as_ref().unwrap().verdicts.as_deref()?;
        serde_json::from_str(v).ok()
    };
    let raven = |v: Option<Value>| v.is_some_and(|v| v["judge"] == "langchain/raven-1");
    let logged = |tag: &str| !files_with(log.path(), tag).is_empty();

    // Forgotten on the other server before this one judges it, by tables from before that.
    let (stays, gone) = (ended("one").await, ended("two").await);
    let stale = now();
    let listed = async || {
        let log = memstore::qa_log::list(&stale, &scope, None);
        let log = Store::refreshing_after(hour, log).await.unwrap();
        let l = log.into_iter().find(|l| l.answer_id == gone);
        !l.expect("listed").episodes.is_empty()
    };
    assert!(listed().await);
    stale.visibility(&scope, memstore::MAIN).await.unwrap();
    forget(&gone).await;
    assert!(listed().await, "the copy is from before the forget");
    let mut shown = String::new();
    let go_on = async {
        while let Some((body, go)) = reads.recv().await {
            shown.push_str(&body);
            go.send(()).unwrap();
        }
    };
    // The server with the old tables may leave it to a later sweep.
    let sweeps = async {
        sweep(&stale).await;
        sweep(&now()).await;
    };
    tokio::select! { _ = sweeps => {}, _ = go_on => {} }
    for tag in ["xrunbackone", "xrunstaysone", "xrunstaystwo"] {
        assert!(shown.contains(tag), "the control, {tag}: {shown}");
    }
    assert!(!shown.contains("xrunbacktwo"), "{shown}");
    assert!(raven(verdicts(&stays).await) && raven(verdicts(&gone).await));

    // Forgotten there while the model reads it.
    let late = ended("late").await;
    let lands = async {
        let (body, go) = reads.recv().await.expect("the model is asked");
        assert!(body.contains("xrunbacklate"), "the control: {body}");
        forget(&late).await;
        go.send(()).unwrap();
        std::future::pending::<()>().await
    };
    let before = now();
    tokio::select! { _ = sweep(&before) => {}, _ = lands => {} }
    let v = verdicts(&late).await;
    assert!(v.is_none(), "{v:?}");
    assert!(
        logged("xrunbackone"),
        "the control: {:?}",
        files_with(log.path(), "session_judge")
    );
    let kept = files_with(log.path(), "xrunbacklate");
    assert!(kept.is_empty(), "in the training log: {kept:?}");

    // The opening of its person's next session is shown beside a session. A sweep, with sessions forgotten as the
    // model is asked about another (`at`: what that one says, and the sessions): what the model was shown.
    let mut asked = async |at: Option<(&str, &[&str])>| -> Vec<String> {
        let mut shown = vec![];
        let answers = async {
            while let Some((body, go)) = reads.recv().await {
                if let Some((_, ids)) = at.filter(|(says, _)| body.contains(says)) {
                    for id in ids {
                        forget(id).await;
                    }
                }
                shown.push(body);
                go.send(()).unwrap();
            }
        };
        let by = now();
        tokio::select! { _ = sweep(&by) => {}, _ = answers => {} }
        shown
    };
    let beside = |shown: &[String], says: &str, next: &str| {
        let of: Vec<&String> = shown.iter().filter(|b| b.contains(says)).collect();
        assert!(!of.is_empty(), "{says} is read: {shown:?}");
        of.iter().any(|b| b.contains(next))
    };
    // Forgotten once the other was judged: the calls that showed it go.
    let (prior, then) = (ended("prior").await, ended("then").await);
    let shown = asked(None).await;
    assert!(
        beside(&shown, "xrunstaysprior", "xrunbackthen"),
        "{shown:?}"
    );
    assert!(raven(verdicts(&prior).await) && logged("xrunbackthen"));
    forget(&then).await;
    let kept = files_with(log.path(), "xrunbackthen");
    assert!(kept.is_empty(), "in the training log: {kept:?}");
    // Forgotten while the model reads the other: its verdict isn't kept, nor the call.
    let (before, upon) = (ended("before").await, ended("upon").await);
    let shown = asked(Some(("xrunstaysbefore", &[&upon]))).await;
    assert!(
        beside(&shown, "xrunstaysbefore", "xrunbackupon"),
        "{shown:?}"
    );
    let v = verdicts(&before).await;
    assert!(!raven(v.clone()), "{v:?}");
    let kept = files_with(log.path(), "xrunbackupon");
    assert!(kept.is_empty(), "in the training log: {kept:?}");
    // Forgotten after the sweep listed them, while the model reads the newest: it reads neither, and a later sweep reads
    // what is left of them.
    let (first, second) = (ended("first").await, ended("second").await);
    let third = ended("third").await;
    let shown = asked(Some(("xrunstaysthird", &[&second, &first]))).await;
    assert!(!shown.is_empty() && raven(verdicts(&third).await));
    for tag in ["xrunstayssecond", "xrunstaysfirst"] {
        assert!(!shown.iter().any(|b| b.contains(tag)), "{tag}: {shown:?}");
    }
    let shown = asked(None).await.join("\n");
    for name in ["first", "second"] {
        let (stays, gone) = (format!("xrunstays{name}"), format!("xrunback{name}"));
        assert!(shown.contains(&stays) && !shown.contains(&gone), "{shown}");
    }
    // Forgotten before, of a session still open: it isn't shown.
    let (ahead, open) = (ended("ahead").await, opened("open").await);
    forget(&open).await;
    let shown = asked(None).await;
    assert!(
        !beside(&shown, "xrunstaysahead", "xrunbackopen"),
        "{shown:?}"
    );
    assert!(raven(verdicts(&ahead).await) && !logged("xrunbackopen"));
    // Forgotten before, of one that went on, and whose person then asked the same again: its row doesn't say the ask.
    // Where a row does, no model is shown it, reading that session or the one before.
    let (_, again) = (ended("prev").await, opened("again").await);
    let idle = |a: &str| format!("mcp:remember_memory:{a}:");
    memstore::sessions::sweep(&now(), &scope, None, false, Duration::ZERO, idle)
        .await
        .unwrap();
    memstore::sessions::flush().await.unwrap();
    forget(&again).await;
    // No model routes advice here: refused, once the session is named by what was asked.
    let same = json!({"session_id": again, "question": "draft the renewal xrunbackagain"});
    platform_call(
        &servers[1],
        Method::POST,
        "/advice",
        ACME_KEY,
        &user,
        Some(&same),
    )
    .await;
    let end = json!({"session_id": again, "outcome": "sent"});
    ask(&servers[1], "/sessions/end", end).await;
    memstore::sessions::flush().await.unwrap();
    let row = async || {
        let log = memstore::qa_log::list(&now(), &scope, None).await.unwrap();
        log.into_iter().find(|l| l.answer_id == again).unwrap()
    };
    let l = row().await;
    assert!(l.question.is_empty(), "{l:?}");
    let text = |t: &str| Arc::new(arrow_array::StringArray::from(vec![t.to_string()])) as _;
    let at = |t: i64| memstore::ts([Some(t)]);
    let (s, commit) = (
        l.session.as_ref().unwrap(),
        uuid::Uuid::new_v4().to_string(),
    );
    let columns = vec![
        ("commit_id", text(&commit)),
        ("answer_id", text(&again)),
        ("asker", text(&l.asker)),
        ("question", text("draft the renewal xrunbackagain")),
        ("cited", text("")),
        ("episodes", text(&l.episodes.join(","))),
        ("asked_at", at(l.asked_at)),
        ("recorded_at", at(memstore::now_micros())),
        ("kind", text("session")),
        ("ended_at", at(s.ended_at.unwrap())),
        ("ended_by", text("agent")),
        ("replaces", text(&s.replaces.join(","))),
    ];
    let of = now();
    let table = of
        .write_target(&scope.namespace(), memstore::QA_LOG)
        .await
        .unwrap();
    memstore::appended(
        &*of.catalog(),
        &table,
        columns,
        memstore::OnConflict::Recommit,
    )
    .await
    .unwrap();
    of.append_ledger(&commit, &scope, memstore::MAIN, "test", &|l| {
        Ok(l.heads(memstore::MAIN))
    })
    .await
    .unwrap();
    let l = row().await;
    assert!(l.question.contains("xrunbackagain"), "{l:?}");
    let shown = asked(None).await.join("\n");
    for tag in ["xrunstaysprev", "xrunstaysagain"] {
        assert!(shown.contains(tag), "the control, {tag}: {shown}");
    }
    assert!(!shown.contains("xrunbackagain"), "{shown}");
}

/// A conversation still held for the next flush when its person is forgotten is never written; someone else's, held
/// beside it, is.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_held_as_its_person_is_forgotten_is_never_written() {
    use crate::isolation::{ACME_KEY, platform_call, platform_servers};
    use reqwest::Method;
    if !crate::own_process(
        "offboarding::a_conversation_held_as_its_person_is_forgotten_is_never_written",
    ) {
        return;
    }
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        // What is held is written when this says so.
        std::env::set_var("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600");
    }
    let dir = tempfile::tempdir().unwrap();
    let (servers, _store) = platform_servers(dir.path(), 1).await;
    let s = servers[0].as_str();
    for (u, tag) in [("u1", "xheldgone"), ("u2", "xheldstays")] {
        let user = [("x-memstore-tenant", "t_leaves"), ("x-memstore-user", u)];
        let ask = async |path: &str, body: Value| -> Value {
            let (status, said) =
                platform_call(s, Method::POST, path, ACME_KEY, &user, Some(&body)).await;
            assert_eq!(status, 200, "{path}: {said}");
            serde_json::from_str(&said).unwrap()
        };
        let v = ask("/sessions", json!({"task": "draft the renewal"})).await;
        let stop = json!({"session_id": v["session_id"], "event": {"kind": "stop"},
                          "conversation_so_far": format!("User: {tag}")});
        ask("/advice", stop).await;
        assert!(
            files_with(dir.path(), tag).is_empty(),
            "{tag} was written, not held"
        );
    }
    let forget = "/tenants/t_leaves/users/u1/forget";
    let (status, said) = platform_call(s, Method::POST, forget, ACME_KEY, &[], None).await;
    assert_eq!(status, 200, "{said}");
    memstore::sessions::flush().await.unwrap();
    assert!(!files_with(dir.path(), "xheldstays").is_empty());
    assert_eq!(files_with(dir.path(), "xheldgone"), Vec::<PathBuf>::new());
}

/// A platform forgets a tenant's user and deletes a tenant for good: what the user wrote, and what the platform
/// ingested for them alone, goes and they are no longer a member, while the rest of the tenant stays; named again
/// they are a new member, who reads nothing shared with the forgotten one. A deleted tenant's org and every file
/// of its memory go, a second delete finds nothing, and the same tenant id later starts a new, empty org under a
/// name never used, even with the same name. A member an admin removed isn't enrolled again by being named.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_user_is_forgotten_and_a_tenant_deleted_for_good() {
    use crate::isolation::{
        ACME_KEY, ADMIN_KEY, GLOBEX_KEY, platform_call, platform_servers, tags_in,
    };
    use reqwest::Method;
    // Its flush would take the sessions other tests left, whose folders may be gone.
    if !crate::own_process("offboarding::a_tenant_user_is_forgotten_and_a_tenant_deleted_for_good")
    {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (servers, _store) = platform_servers(dir.path(), 1).await;
    let s = servers[0].as_str();
    let user = |u: &'static str| vec![("x-memstore-tenant", "t_gone"), ("x-memstore-user", u)];

    // Two users of one tenant (made by its first request, with a name) each remember a note the whole tenant
    // reads; u1 also starts and ends a session. The platform ingests a third note.
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/sessions",
        ACME_KEY,
        &[
            ("x-memstore-tenant", "t_gone"),
            ("x-memstore-user", "u1"),
            ("x-memstore-tenant-name", "Gone%20Co"),
            ("x-memstore-user-email", "xtenantuoneemail%40example.com"),
        ],
        Some(&json!({"task": "draft the renewal"})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let session: Value = serde_json::from_str(&body).unwrap();
    // After a turn, a stop with the conversation so far and no question: kept on the session, nothing to say.
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/advice",
        ACME_KEY,
        &user("u1"),
        Some(
            &json!({"session_id": session["session_id"], "event": {"kind": "stop"},
                     "conversation_so_far": "user: draft it\nassistant: xtenantstopconvo"}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["op"],
        "none",
        "{body}"
    );
    let mut ids = vec![];
    for (u, tag) in [("u1", "xtenantuonenote"), ("u2", "xtenantutwonote")] {
        let (status, body) = platform_call(
            s,
            Method::POST,
            "/remember",
            ACME_KEY,
            &user(u),
            Some(&json!({"source": format!("note:{tag}"), "body": format!("{tag} owner"), "acl": ["group:all"]})),
        )
        .await;
        assert_eq!(status, 200, "{u} remembers: {body}");
        ids.push(json!([
            serde_json::from_str::<Value>(&body).unwrap()["episode_id"]
        ]));
    }
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/sessions/end",
        ACME_KEY,
        &user("u1"),
        Some(&json!({"session_id": session["session_id"], "transcript": "xtenantsessionbody", "outcome": "success"})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let now = chrono::Utc::now().timestamp_micros();
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/ingest",
        ACME_KEY,
        &[("x-memstore-tenant", "t_gone")],
        Some(
            &json!({"episodes": [{"source": "note:xtenantingested", "body": "xtenantingested owner",
                                   "occurred_at": now, "acl": ["group:all"]}]}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    ids.extend(
        serde_json::from_str::<Value>(&body).unwrap()["episode_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| json!([i])),
    );
    let episodes = json!({"calls": ids});
    let tags = ["xtenantuonenote", "xtenantutwonote", "xtenantingested"];
    // The platform ingests a note only u1 reads, and one u1 and u2 read.
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/ingest",
        ACME_KEY,
        &[("x-memstore-tenant", "t_gone")],
        Some(&json!({"episodes": [
            {"source": "note:xtenantsoleone", "body": "xtenantsoleone owner", "occurred_at": now, "acl": ["user:u1"]},
            {"source": "note:xtenantshared", "body": "xtenantshared owner", "occurred_at": now,
             "acl": ["user:u1", "user:u2"]}]})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let theirs = json!({"calls": serde_json::from_str::<Value>(&body).unwrap()["episode_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| json!([i]))
        .collect::<Vec<_>>()});
    let their_tags = ["xtenantsoleone", "xtenantshared"];
    let (_, body) = platform_call(
        s,
        Method::POST,
        "/episode",
        ACME_KEY,
        &user("u1"),
        Some(&theirs),
    )
    .await;
    assert_eq!(tags_in(&body, &their_tags), their_tags, "{body}");
    let (_, body) = platform_call(
        s,
        Method::POST,
        "/episode",
        ACME_KEY,
        &user("u2"),
        Some(&episodes),
    )
    .await;
    assert_eq!(tags_in(&body, &tags), tags, "{body}");
    let (_, body) = platform_call(s, Method::GET, "/tenants/t_gone", ACME_KEY, &[], None).await;
    let org = serde_json::from_str::<Value>(&body).unwrap()["org"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(org.starts_with("gone_co_"), "{body}");
    let members = |shown: &str| -> Vec<String> {
        let v: Value = serde_json::from_str(shown).unwrap();
        v["view"]["members"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    };
    let show = json!({"op": "show", "org": org});
    let (_, shown) = post(&format!("{s}/admin"), ADMIN_KEY, &show).await;
    assert_eq!(members(&shown).len(), 2, "{shown}");
    assert!(shown.contains("xtenantuoneemail@example.com"), "{shown}");
    let before = members(&shown);

    // Another platform can't forget or delete it: it has no such tenant.
    for (method, path) in [
        (Method::POST, "/tenants/t_gone/users/u1/forget"),
        (Method::DELETE, "/tenants/t_gone"),
    ] {
        let (status, body) = platform_call(s, method, path, GLOBEX_KEY, &[], None).await;
        assert_eq!(status, 404, "globex {path}: {body}");
    }

    // The stop held it for the next flush; flushed, it is on main for the forget to take.
    memstore::sessions::flush().await.unwrap();
    assert!(
        !files_with(dir.path(), "xtenantstopconvo").is_empty(),
        "the stop's conversation is kept"
    );
    // u1 is forgotten: their note and session go, they are no longer a member, and u2's note and the ingested
    // one stay.
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/tenants/t_gone/users/u1/forget",
        ACME_KEY,
        &[],
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let forgotten: Value = serde_json::from_str(&body).unwrap();
    assert!(
        forgotten["forgotten"][&org]["episodes"].as_u64() >= Some(2),
        "{body}"
    );
    let (_, body) = platform_call(
        s,
        Method::POST,
        "/episode",
        ACME_KEY,
        &user("u2"),
        Some(&episodes),
    )
    .await;
    assert_eq!(
        tags_in(&body, &tags),
        ["xtenantutwonote", "xtenantingested"],
        "{body}"
    );
    let (_, shown) = post(&format!("{s}/admin"), ADMIN_KEY, &show).await;
    assert_eq!(members(&shown).len(), 1, "{shown}");
    assert!(!shown.contains("xtenantuoneemail"), "{shown}");
    // What the platform ingested for u1 alone goes; what u2 reads too stays theirs.
    assert_eq!(
        files_with(dir.path(), "xtenantsoleone"),
        Vec::<PathBuf>::new()
    );
    let (_, body) = platform_call(
        s,
        Method::POST,
        "/episode",
        ACME_KEY,
        &user("u2"),
        Some(&theirs),
    )
    .await;
    assert_eq!(tags_in(&body, &their_tags), ["xtenantshared"], "{body}");
    // u1 named again is another member, who reads what the whole tenant does and nothing the forgotten one did.
    let (_, body) = platform_call(
        s,
        Method::POST,
        "/episode",
        ACME_KEY,
        &user("u1"),
        Some(&theirs),
    )
    .await;
    assert!(tags_in(&body, &their_tags).is_empty(), "{body}");
    let (_, body) = platform_call(
        s,
        Method::POST,
        "/episode",
        ACME_KEY,
        &user("u1"),
        Some(&episodes),
    )
    .await;
    assert_eq!(
        tags_in(&body, &tags),
        ["xtenantutwonote", "xtenantingested"],
        "{body}"
    );
    let (_, shown) = post(&format!("{s}/admin"), ADMIN_KEY, &show).await;
    let now_members = members(&shown);
    assert_eq!(now_members.len(), 2, "{shown}");
    assert!(
        now_members.iter().filter(|m| !before.contains(m)).count() == 1,
        "u1 is a member under a new name: {before:?} then {now_members:?}"
    );

    // A path names one tenant, after exactly one `/tenants`.
    let (status, body) = platform_call(
        s,
        Method::DELETE,
        "/tenants/tenantst_gone",
        ACME_KEY,
        &[],
        None,
    )
    .await;
    assert_eq!(status, 404, "{body}");

    // The tenant is deleted: its org and its files go, and a second delete finds nothing.
    assert!(
        !files_with(dir.path(), "xtenantingested").is_empty(),
        "the tenant's memory is in its files"
    );
    let (status, body) =
        platform_call(s, Method::DELETE, "/tenants/t_gone", ACME_KEY, &[], None).await;
    assert_eq!(
        (
            status,
            serde_json::from_str::<Value>(&body).unwrap()["deleted"].clone()
        ),
        (200, json!(true)),
        "{body}"
    );
    for (method, what) in [
        (Method::DELETE, "a second delete"),
        (Method::GET, "the tenant"),
    ] {
        let (status, body) = platform_call(s, method, "/tenants/t_gone", ACME_KEY, &[], None).await;
        assert_eq!(status, 404, "{what}: {body}");
    }
    let (_, shown) = post(&format!("{s}/admin"), ADMIN_KEY, &show).await;
    assert_eq!(
        serde_json::from_str::<Value>(&shown).unwrap()["view"],
        Value::Null,
        "{shown}"
    );
    for tag in tags
        .iter()
        .chain(&their_tags)
        .chain(&["xtenantsessionbody", "xtenantstopconvo"])
    {
        let held = files_with(dir.path(), tag);
        assert!(held.is_empty(), "{tag} is still in {held:?}");
    }

    // The same tenant id later, with the same name: a new org under a name never used, with nothing of the old
    // one's in it.
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/sessions",
        ACME_KEY,
        &[
            ("x-memstore-tenant", "t_gone"),
            ("x-memstore-user", "u2"),
            ("x-memstore-tenant-name", "Gone%20Co"),
        ],
        Some(&json!({"task": "anything left?"})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (_, body) = platform_call(s, Method::GET, "/tenants/t_gone", ACME_KEY, &[], None).await;
    let again = serde_json::from_str::<Value>(&body).unwrap()["org"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(again, format!("{org}_2"), "{body}");
    let (_, body) = platform_call(
        s,
        Method::POST,
        "/episode",
        ACME_KEY,
        &user("u2"),
        Some(&episodes),
    )
    .await;
    assert!(tags_in(&body, &tags).is_empty(), "{body}");
    let (_, body) = platform_call(
        s,
        Method::POST,
        "/query",
        ACME_KEY,
        &user("u2"),
        Some(&json!({"calls": [[{"find": "passages", "text": "owner", "limit": 100}]]})),
    )
    .await;
    assert!(tags_in(&body, &tags).is_empty(), "{body}");

    // An admin removes u2 there: named again, they are refused, not enrolled.
    let (_, shown) = post(
        &format!("{s}/admin"),
        ADMIN_KEY,
        &json!({"op": "show", "org": again}),
    )
    .await;
    let u2 = members(&shown).pop().unwrap();
    let (status, body) = post(
        &format!("{s}/admin"),
        ADMIN_KEY,
        &json!({"op": "remove_member", "org": again, "user": u2}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/episode",
        ACME_KEY,
        &user("u2"),
        Some(&episodes),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("member_removed"), "{body}");
}

/// A person's About you (`memstore::about`, `/about`) is theirs alone and goes with them. Carol writes her basics and
/// five lines in acme, which folds profiles: a session of hers starts with them, whatever its task. Bob, a member, and
/// Alice, acme's admin, read none of it (their own About you, their sessions' starts), and a service key has none.
/// She forgets a line: it leaves her About you and her sessions' starts. She resets: nothing of it is read again. Then
/// acme's admin forgets Carol: her basics and lines are in no file of the warehouse or the index.
#[tokio::test(flavor = "multi_thread")]
async fn about_you_is_its_owners_alone_and_goes_with_them() {
    if !crate::own_process("offboarding::about_you_is_its_owners_alone_and_goes_with_them") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&warehouse).unwrap();
    let model = crate::isolation::profile_model(String::new(), Default::default()).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_INDEX_URI", &index_dir);
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &model);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_KEEP", "off");
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
    }
    let roots = [warehouse.as_path(), index_dir.as_path()];
    let in_files =
        |tag: &str| -> Vec<PathBuf> { roots.iter().flat_map(|r| files_with(r, tag)).collect() };
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let (listener, port) = bound();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            token_auth: Some(token_auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::get(s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}, {"user": "carol@acme.com"}]}),
        json!({"op": "set_settings", "org": "acme", "settings": {"profile": true}}),
    ] {
        admin(s, change).await;
    }
    let [alice, bob, carol] =
        ["alice@acme.com", "bob@acme.com", "carol@acme.com"].map(|u| id_token(&issuer, u));
    let about = async |bearer: &str, body: Value| -> (u16, Value) {
        let (status, raw) = post(&format!("{s}/about?org=acme"), bearer, &body).await;
        (status, serde_json::from_str(&raw).unwrap_or(Value::Null))
    };
    let start = async |bearer: &str, task: &str| -> String {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "start_session", "arguments": {"harness": "test", "context": task}}});
        let (_, raw) = post(&format!("{s}/mcp?org=acme"), bearer, &call).await;
        let v: Value = serde_json::from_str(&raw).unwrap();
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };

    // Her basics, and five lines (the fifth folds her profile).
    let (status, v) = about(
        &carol,
        json!({"op": "set", "about": {"name": "xaboutname Carol", "work": "support lead"}}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let tags = ["xabline0", "xabline1", "xabline2", "xabline3", "xabline4"];
    for t in tags {
        let (status, v) = about(
            &carol,
            json!({"op": "add", "text": format!("{t}: I want replies that lead with the answer")}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
    }
    let doc = memstore::profile::document("carol@acme.com");
    let acme = Scope::org("acme").unwrap();
    let carol_reads = memstore::Principal::new("carol@acme.com", &[]);
    let profile = || async {
        store
            .pin(&acme, memstore::MAIN)
            .await
            .unwrap()
            .document(&store, &carol_reads, &doc, None)
            .await
            .unwrap()
    };
    let t = Instant::now();
    while profile().await.is_none() {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "her profile was never folded"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // A session of hers starts with them, whatever its task.
    let handed = start(&carol, "plan the team offsite").await;
    assert!(
        handed.contains("xaboutname") && handed.contains("xabline0"),
        "{handed}"
    );
    let (_, v) = about(&carol, json!({"op": "get"})).await;
    assert!(v.to_string().contains("xabline4"), "{v}");

    // No one else reads it: a member, the org's admin, a service key.
    for bearer in [&bob, &alice] {
        let (status, v) = about(bearer, json!({"op": "get"})).await;
        assert_eq!(status, 200, "{v}");
        assert!(!v.to_string().contains("xab"), "{v}");
        let handed = start(bearer, "plan the team offsite").await;
        assert!(!handed.contains("xab"), "{handed}");
    }
    let writer = "msk_aboutwriterkey0123456789abcdef0123";
    admin(
        s,
        json!({"op": "create_key", "org": "acme", "name": "writer", "role": "writer", "key": writer}),
    )
    .await;
    for key in [ADMIN_KEY, writer] {
        let (status, v) = about(key, json!({"op": "get"})).await;
        assert_eq!(status, 403, "{v}");
        let (status, v) = about(key, json!({"op": "set", "about": {"name": "xabkeywrote"}})).await;
        assert_eq!(status, 403, "{v}");
    }
    // Nor changes it: what Bob forgets by her line's notes is refused (they aren't his), and hers stay.
    let (_, v) = about(&carol, json!({"op": "get"})).await;
    let line = |v: &Value, tag: &str| -> Value {
        v["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["text"].as_str().unwrap_or_default().contains(tag))
            .unwrap_or_else(|| panic!("no line with {tag}: {v}"))["notes"]
            .clone()
    };
    let notes = line(&v, "xabline2");
    let (status, b) = about(&bob, json!({"op": "forget", "notes": notes})).await;
    assert_eq!(status, 400, "{b}");
    let (_, v) = about(&carol, json!({"op": "get"})).await;
    assert!(v.to_string().contains("xabline2"), "{v}");

    // She forgets a line: it leaves her About you and her sessions' starts.
    let (status, v) = about(&carol, json!({"op": "forget", "notes": notes})).await;
    assert_eq!(status, 200, "{v}");
    let t = Instant::now();
    loop {
        let (_, v) = about(&carol, json!({"op": "get"})).await;
        let handed = start(&carol, "plan the team offsite").await;
        if !v.to_string().contains("xabline2") && !handed.contains("xabline2") {
            assert!(v.to_string().contains("xabline0"), "{v}");
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "a forgotten line stayed: {v} {handed}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // She turns learning off, then resets: nothing of it is read again, by her or her sessions, and learning
    // stays off.
    let (status, v) = about(
        &carol,
        json!({"op": "set", "about": {"name": "xaboutname Carol", "learn": false}}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = about(&carol, json!({"op": "reset"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(!v.to_string().contains("xab"), "{v}");
    assert_eq!(v["about"]["learn"], json!(false), "{v}");
    let handed = start(&carol, "plan the team offsite").await;
    assert!(!handed.contains("xab"), "{handed}");
    let t = Instant::now();
    while let Some((_, _, body)) = profile().await {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "her profile after a reset: {}",
            String::from_utf8_lossy(&body)
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // Acme's admin forgets Carol: none of it is stored.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    for t in ["xaboutname"].iter().chain(&tags) {
        assert_eq!(in_files(t), Vec::<PathBuf>::new(), "{t} still stored");
    }
}

/// The alert rules standing in `scope` now, by name (`memstore::trace_monitors::standing`).
async fn rules_now(store: &Store, scope: &Scope) -> Vec<String> {
    memstore::trace_monitors::standing(store, scope, "alert_rule")
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect()
}

/// A person removed while their session's rows were being committed has them forgotten by the flush that committed
/// them, or, where that forget is cut short by a panic, by the next flush.
#[tokio::test(flavor = "multi_thread")]
async fn a_forget_cut_short_is_made_again_by_the_next_flush() {
    if !crate::own_process("offboarding::a_forget_cut_short_is_made_again_by_the_next_flush") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let plain = Store::new(catalog.clone());
    let served = Arc::new(DemoteMidForget {
        aside: Default::default(),
        inner: catalog.clone(),
        store: Store::new(catalog),
        armed: Default::default(),
        rewrite: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        made: Default::default(),
        dropped: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        resends: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    });
    let store = Store::new(served.clone());
    let carol = "carol@acme.com";
    let mut joins = Event::new("svc:platform", "member.add", "acme").user(carol);
    joins.role = Some("member".into());
    let events = [Event::new("svc:platform", "org.create", "acme"), joins];
    plain.append_directory(&events).await.unwrap();
    let acme = Scope::org("acme").unwrap();
    plain.ensure_scope(&acme).await.unwrap();

    let args = json!({"context": "xqcutshort plan the offsite"});
    let who = memstore::Principal::new(carol, &[]);
    // The removal a forget begins with, before it deletes anything.
    let removal = Event::new("svc:platform", "member.remove", "acme")
        .user(carol)
        .detail(memstore::people::directory::FORGET);
    *served.leaves.lock().unwrap() = Some(removal);
    memstore::sessions::start(&store, &acme, &who, &[], &args, None, false, None)
        .await
        .unwrap();
    // In a task: whether it survives the panic is not what is asked here.
    let _ = tokio::spawn(memstore::sessions::flush()).await;
    assert!(served.leaves.lock().unwrap().is_none(), "never removed");
    assert!(served.panics.lock().unwrap().is_none(), "never cut short");
    assert!(
        !files_with(dir.path(), "xqcutshort").is_empty(),
        "nothing was left to forget"
    );

    memstore::sessions::flush().await.unwrap();
    let left = files_with(dir.path(), "xqcutshort");
    assert!(
        left.is_empty(),
        "a forgotten person's session is kept: {left:?}"
    );

    // Someone an admin only removes keeps what they did: removed as a flush commits a session of theirs, neither it nor
    // the note they wrote before is forgotten, and one still held as they were removed is written.
    let dan = "dan@acme.com";
    let mut joins = Event::new("svc:platform", "member.add", "acme").user(dan);
    joins.role = Some("member".into());
    plain.append_directory(&[joins]).await.unwrap();
    let source = format!("{}:{dan}:note:dan", memstore::REMEMBER_SOURCE);
    let note = Episode::new(&source, b"xqdansnote", &["group:acme.all"]);
    plain.commit(&acme, dan, &[note], &[]).await.unwrap();
    let who = memstore::Principal::new(dan, &[]);
    let start = async |said: &str| {
        let args = json!({"context": format!("{said} plan the offsite")});
        memstore::sessions::start(&store, &acme, &who, &[], &args, None, false, None)
            .await
            .unwrap();
    };
    start("xqdancommits").await;
    let removal = Event::new("svc:platform", "member.remove", "acme").user(dan);
    *served.leaves.lock().unwrap() = Some(removal);
    memstore::sessions::flush().await.unwrap();
    assert!(served.leaves.lock().unwrap().is_none(), "never removed");
    start("xqdanheld").await;
    memstore::sessions::flush().await.unwrap();
    for t in ["xqdansnote", "xqdancommits", "xqdanheld"] {
        assert!(!files_with(dir.path(), t).is_empty(), "{t} was forgotten");
    }
    // Forgotten after all, he keeps nothing, what is held as he is forgotten neither.
    start("xqdanlast").await;
    let operator = memstore::people::directory::Actor {
        user: "svc:platform".into(),
        superuser: true,
        ..Default::default()
    };
    memstore::offboard::forget_user(&plain, &operator, dan, Some("acme"))
        .await
        .unwrap();
    memstore::sessions::flush().await.unwrap();
    for t in ["xqdansnote", "xqdancommits", "xqdanheld", "xqdanlast"] {
        let left = files_with(dir.path(), t);
        assert!(left.is_empty(), "{t} is kept: {left:?}");
    }
}

/// What of a session had arrived before a delete by its source, and is written after it, is taken by it: the first time
/// the source is deleted and when it is deleted again with nothing of it there. A commit that waits with it lands. What
/// arrives after a delete is kept, though the first was timed by a clock an hour ahead and the second by one behind it.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_by_source_takes_a_part_on_its_way() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let acme = Scope::org("acme").unwrap();
    for scope in [&Scope::Org, &acme] {
        store.ensure_scope(scope).await.unwrap();
    }
    // Two other servers: one whose clock is an hour ahead, which deletes first, and one whose clock isn't.
    let ahead = Store::new(store.catalog()).with_clock_offset(Duration::from_secs(3600), true);
    let behind = Store::new(store.catalog());
    let of = "mcp:remember_memory:amy@acme.com:memstore:transcript:claude-code:launch:";
    let (source, beside) = (format!("{of}s-way"), format!("{of}s-beside"));
    let part = |source: &str, said: &str| {
        let body = format!("User: xqway{said}");
        Episode::sourced(source, body.as_bytes(), &["user:amy@acme.com"]).without_text_index()
    };
    // Which of the parts said so far another server's readers find, read afresh.
    let found = async |ids: &[(String, String)]| -> Vec<String> {
        let now = Store::new(store.catalog());
        let kept = now.current_episodes(&acme).await.unwrap();
        let found = ids.iter().filter(|(_, id)| kept.contains_key(id));
        found.map(|(said, _)| said.clone()).collect()
    };
    let mut sent = vec![];
    for (round, other) in [("first", &ahead), ("again", &behind)] {
        let arrived = store.arrival(&acme, |s| s == source).await.unwrap();
        let target = AclTarget::Source(source.clone());
        other
            .retract_episodes(&acme, "test", &target)
            .await
            .unwrap();
        let (late, near) = (
            part(&source, &format!("late{round}")),
            part(&beside, &format!("beside{round}")),
        );
        let (gone, kept) = tokio::join!(
            store.commit_arrived(&acme, "test", std::slice::from_ref(&late), &arrived),
            store.commit(&acme, "test", std::slice::from_ref(&near), &[]),
        );
        kept.unwrap();
        sent.push((format!("late{round}"), late.episode_id.clone()));
        sent.push((format!("beside{round}"), near.episode_id.clone()));
        assert_eq!(gone.unwrap(), None, "{round}: written after its delete");
    }
    assert_eq!(found(&sent).await, ["besidefirst", "besideagain"]);
    let arrived = store.arrival(&acme, |s| s == source).await.unwrap();
    let new = part(&source, "new");
    let kept = store.commit_arrived(&acme, "test", std::slice::from_ref(&new), &arrived);
    assert!(kept.await.unwrap().is_some(), "it arrived after the delete");
    sent.push(("new".into(), new.episode_id.clone()));
    assert_eq!(found(&sent).await, ["besidefirst", "besideagain", "new"]);
}

/// A deleted record written again while a purge takes it leaves no copy of its text behind and isn't answered as saved,
/// whether its row went before the commit missed the body or after it wrote the body back. Nor does a record of someone
/// removed from the org meanwhile and forgotten there.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_written_back_goes_with_its_erased_record() {
    if !crate::own_process("offboarding::a_body_written_back_goes_with_its_erased_record") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (rows, bodies) = (dir.path().join("rows"), dir.path().join("bodies-back"));
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var(
            "AMPUP_MEMORY_TEST",
            format!(
                "pause_after_rows={};pause_after_bodies={}",
                rows.display(),
                bodies.display()
            ),
        );
    }
    let store = crate::local_store(dir.path()).await;
    let acme = Scope::org("acme").unwrap();
    for scope in [&Scope::Org, &acme] {
        store.ensure_scope(scope).await.unwrap();
    }
    let other = Store::new(store.catalog());
    // The commit stands where `at` holds it: within 10 seconds, or the test fails with the file it waited for.
    let reached = async |at: &Path, writes: &tokio::task::JoinHandle<_>| {
        let (file, began) = (at.with_extension("reached"), Instant::now());
        while !file.exists() {
            assert!(
                !writes.is_finished() && began.elapsed() < Duration::from_secs(10),
                "{} never came; the commit had ended: {}",
                file.display(),
                writes.is_finished()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let bea = "bea@acme.com";
    let member = Event::new("test", "member.add", "acme").user(bea);
    let org = [Event::new("test", "org.create", "acme"), member];
    store.append_directory(&org).await.unwrap();
    let operator = memstore::people::directory::Actor {
        user: "svc:platform".into(),
        superuser: true,
        ..Default::default()
    };
    for (tag, late, removed) in [
        ("xqbackearly", false, false),
        ("xqbacklate", true, false),
        ("xqbackremoved", true, true),
    ] {
        let text = || files_with(dir.path(), tag);
        let source = match removed {
            true => format!("mcp:remember_memory:{bea}:{tag}"),
            false => format!("note:{tag}"),
        };
        let record = Episode::new(&source, tag.as_bytes(), &["*"]);
        let one = std::slice::from_ref(&record);
        store.commit(&acme, "test", one, &[]).await.unwrap();
        assert!(!text().is_empty(), "{tag}");
        let table = other.write_target(&acme.namespace(), "episodes").await;
        let table = table.unwrap();
        let (files, id) = (table.file_io(), &record.episode_id);
        let body = format!("{}/bodies/{id}", table.metadata().location());
        assert!(files.exists(&body).await.unwrap(), "{tag}: {body}");
        if !removed {
            let target = AclTarget::Episode(record.episode_id.clone());
            store
                .retract_episodes(&acme, "test", &target)
                .await
                .unwrap();
        }
        for at in [&rows, &bodies] {
            let _ = std::fs::remove_file(at.with_extension("reached"));
        }
        std::fs::write(&rows, "").unwrap();
        let (again, scope, sent) = (store.clone(), acme.clone(), record.clone());
        let writes = tokio::spawn(async move { again.commit(&scope, "test", &[sent], &[]).await });
        reached(&rows, &writes).await;
        if late {
            // The body goes, the row stays: the commit writes the body back, and only then does the purge run.
            files.delete(&body).await.unwrap();
            std::fs::write(&bodies, "").unwrap();
            std::fs::remove_file(&rows).unwrap();
            reached(&bodies, &writes).await;
            assert!(
                files.exists(&body).await.unwrap(),
                "{tag}: not written back"
            );
        }
        // As a purge that deleted the body before: the rows go now.
        if removed {
            let gone = memstore::offboard::forget_user(&other, &operator, bea, Some("acme")).await;
            assert_eq!(gone.unwrap()["forgotten"]["acme"]["episodes"], 1);
        } else {
            let purged = other.purge_retracted_in(&acme.namespace()).await.unwrap();
            assert_eq!(purged.episodes, 1, "{tag}");
        }
        if late {
            // The one it wrote back after the purge's last look at it.
            let out = files.new_output(&body).unwrap();
            out.write(Bytes::from(tag)).await.unwrap();
        }
        let _ = std::fs::remove_file(&rows);
        let _ = std::fs::remove_file(&bodies);
        let saved = writes.await.unwrap();
        assert_eq!(text().len(), 0, "{tag}: written back");
        assert!(saved.is_err(), "{tag}: answered as saved: {saved:?}");
    }
}

/// A commit whose memory is deleted and made again between its rows and its ledger row isn't answered as saved, and
/// the new memory's ledger holds no row of it: a save's, and one that is checked on its own. Sent again, it is saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_under_way_is_refused_once_its_memory_is_made_again() {
    use futures::TryStreamExt as _;
    for (case, checked) in [("saved", false), ("checked", true)] {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::local_store(dir.path()).await;
        let acme = Scope::org("acme").unwrap();
        for scope in [&Scope::Org, &acme] {
            store.ensure_scope(scope).await.unwrap();
        }
        let served = sends_again(&store.catalog(), &store);
        let writer = Store::new(served.clone());
        let note = |tag: &str| Episode::new(&format!("note:{tag}"), tag.as_bytes(), &["*"]);
        writer
            .commit(&acme, "test", &[note("xqfirst")], &[])
            .await
            .unwrap();
        let (reached, at) = tokio::sync::oneshot::channel();
        let (go, held) = tokio::sync::oneshot::channel();
        let hold = Held {
            ns: NamespaceIdent::new("memory_system".into()),
            reached,
            go: held,
        };
        *served.late.lock().unwrap() = Some((memstore::LEDGER, 1, hold));
        let save = {
            let (w, scope, record) = (writer.clone(), acme.clone(), note("xqlate"));
            async move {
                match checked {
                    false => w.commit(&scope, "test", &[record], &[]).await.map(drop),
                    true => {
                        let id = w.write_pending(&scope, &[record], &[]).await?;
                        w.append_ledger(&id, &scope, memstore::MAIN, "test", &|l| {
                            Ok(l.heads(memstore::MAIN))
                        })
                        .await
                    }
                }
            }
        };
        let write = tokio::spawn(save);
        tokio::time::timeout(Duration::from_secs(20), at)
            .await
            .expect("the commit never got to the ledger")
            .unwrap();
        memstore::offboard::purge_memory(&store, "acme")
            .await
            .unwrap();
        store.forget_ledger("acme").await.unwrap();
        store.ensure_scope(&acme).await.unwrap();
        go.send(()).unwrap();
        let refused = write.await.unwrap();
        let rows = async || {
            let system = NamespaceIdent::new("memory_system".into());
            let ledger = TableIdent::new(system, memstore::LEDGER.into());
            let ledger = store.catalog().load_table(&ledger).await.unwrap();
            let read = ledger.scan().build().unwrap().to_arrow().await.unwrap();
            let read: Vec<arrow_array::RecordBatch> = read.try_collect().await.unwrap();
            let scopes = read.iter().flat_map(|b| memstore::strings(b, "scope"));
            scopes.filter(|s| *s == acme.namespace()).count()
        };
        assert_eq!(rows().await, 0, "{case}: a row in the new org's ledger");
        let why = refused.expect_err(case).to_string();
        assert!(why.contains("Send it again"), "{case}: {why}");
        writer
            .commit(&acme, "test", &[note("xqlate")], &[])
            .await
            .unwrap();
        assert_eq!(rows().await, 1, "{case}");
    }
}

/// Usage totals, spans, model calls, scores and scripts whose write began before their org or team was deleted, cleared
/// or purged are refused, also as their rows are about to be added, and leave nothing in the one of that name now. What
/// begins after is kept, but while a clear runs it is refused: the clear may be about to take the table it went to.
#[tokio::test(flavor = "multi_thread")]
async fn a_side_row_is_kept_only_by_the_org_its_write_began_in() {
    // A clear writes every session row this process holds, other tests' too.
    if !crate::own_process("offboarding::a_side_row_is_kept_only_by_the_org_its_write_began_in") {
        return;
    }
    const KINDS: [&str; 5] = [
        "usage_days",
        "otel_spans",
        "otel_calls",
        "otel_scores",
        "advice_scripts",
    ];
    async fn write(
        s: Store,
        scope: Scope,
        kind: &str,
        tag: &str,
        began: i64,
    ) -> anyhow::Result<()> {
        let (id, episode) = (tag.to_string(), "00".to_string());
        let kept = async {
            match kind {
                "usage_days" => {
                    let day = ("2026-01-01".to_string(), json!({"skills": tag}).to_string());
                    s.put_usage_days(&scope, "alice@acme.com", "m-1", &[day])
                        .await
                }
                "otel_spans" => {
                    let span = memstore::otel_spans::SpanRow {
                        trace_id: "ab".repeat(16).into(),
                        span_id: id.into(),
                        episode: episode.into(),
                        span: "{}".into(),
                        ..Default::default()
                    };
                    s.write_otel_spans(&scope, &[span]).await
                }
                "otel_calls" => {
                    let call = memstore::otel_calls::CallRow {
                        call_id: id.into(),
                        episode: episode.into(),
                        ..Default::default()
                    };
                    s.write_otel_calls(&scope, &[call]).await
                }
                "otel_scores" => {
                    let score = memstore::otel_scores::ScoreRow {
                        trace_id: "ab".repeat(16),
                        rule: id,
                        episodes: vec![episode],
                        ..Default::default()
                    };
                    s.write_otel_scores(&scope, &[score]).await
                }
                _ => {
                    let script = memstore::scripts::ScriptRow {
                        script_id: id,
                        owner: String::new(),
                        generation: 0,
                        episodes: vec![episode],
                        body: "{}".into(),
                    };
                    s.write_scripts(&scope, "", &[script]).await
                }
            }
        };
        let began = memstore::forgets::Begun::At(began);
        memstore::log_org::since(Some(began), kept).await
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let url = servers(&store, &issuer, vec![store.catalog()])
        .await
        .remove(0);
    let served = sends_again(&store.catalog(), &store);
    let writer = Store::new(served.clone());
    let make = json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"});
    let team = json!({"op": "create_team", "org": "acme", "team": "t"});
    let clear = json!({"op": "clear_org", "org": "acme", "confirm": "acme"});
    admin(&url, make.clone()).await;
    admin(&url, team.clone()).await;
    let now = async || {
        let read = store.directory_loaded_after(Some(std::time::Instant::now()));
        read.await.unwrap().last_at
    };
    let (org, t) = (
        Scope::org("acme").unwrap(),
        Scope::team("acme", "t").unwrap(),
    );
    let purge = json!({"op": "purge_team", "org": "acme", "team": "t", "confirm": "t"});
    let delete = json!({"op": "delete_org", "org": "acme", "confirm": "acme"});
    let cases = [
        ("cleared", &org, vec![clear.clone()]),
        (
            "made",
            &org,
            vec![delete.clone(), make.clone(), team.clone()],
        ),
        ("purged", &t, vec![purge, team.clone()]),
        ("teamcleared", &t, vec![clear]),
        (
            "teammade",
            &t,
            vec![delete.clone(), make.clone(), team.clone()],
        ),
    ];
    for ((case, scope, ends), held) in cases.into_iter().zip(KINDS) {
        let before = now().await;
        for kind in KINDS {
            write(writer.clone(), scope.clone(), kind, "xqfirst", before)
                .await
                .unwrap_or_else(|e| panic!("{case}, {kind}: {e:#}"));
        }
        let (reached, at) = tokio::sync::oneshot::channel();
        let (go, wait) = tokio::sync::oneshot::channel();
        let hold = Held {
            ns: NamespaceIdent::new(scope.namespace()),
            reached,
            go: wait,
        };
        *served.late.lock().unwrap() = Some((held, 1, hold));
        let late = format!("xqlate{case}");
        let under_way = tokio::spawn({
            let (w, scope, late) = (writer.clone(), scope.clone(), late.clone());
            async move { write(w, scope, held, &late, before).await }
        });
        tokio::time::timeout(Duration::from_secs(20), at)
            .await
            .expect("the rows were never added")
            .unwrap();
        for end in ends {
            admin(&url, end).await;
        }
        // The one of that name now has a table of its own by then.
        write(store.clone(), scope.clone(), held, "xqnew", now().await)
            .await
            .unwrap();
        go.send(()).unwrap();
        let said = under_way.await.unwrap();
        assert!(said.is_err(), "{case}, {held}: answered as saved");
        for kind in KINDS {
            let said = write(writer.clone(), scope.clone(), kind, &late, before).await;
            let why = said.expect_err(&format!("{case}, {kind}")).to_string();
            assert!(
                why.contains(memstore::retry::DELETED),
                "{case}, {kind}: {why}"
            );
        }
        let left = files_with(dir.path(), &late);
        assert!(left.is_empty(), "{case}: {left:?}");
        let (after, tag) = (now().await, format!("xqafter{case}"));
        for kind in KINDS {
            write(writer.clone(), scope.clone(), kind, &tag, after)
                .await
                .unwrap_or_else(|e| panic!("{case}, {kind}: {e:#}"));
        }
        assert!(!files_with(dir.path(), &tag).is_empty(), "{case}");
    }

    // Deleted and made again as a server that knows nothing of it yet looks for the table: the one it finds is the new
    // org's.
    let before = now().await;
    let (reached, at) = tokio::sync::oneshot::channel();
    let (go, wait) = tokio::sync::oneshot::channel();
    *served.waits.lock().unwrap() = Some(("usage_days", reached, wait));
    let knows_nothing = Store::new(served.clone());
    let late = write(knows_nothing, org.clone(), "usage_days", "xqlate", before);
    let late = tokio::spawn(late);
    at.await.unwrap();
    for end in [delete, make, team] {
        admin(&url, end).await;
    }
    write(
        store.clone(),
        org.clone(),
        "usage_days",
        "xqnew",
        now().await,
    )
    .await
    .unwrap();
    go.send(()).unwrap();
    late.await
        .unwrap()
        .expect_err("kept in the new org's table");

    let before = now().await;
    write(writer.clone(), org.clone(), "usage_days", "xqfirst", before)
        .await
        .unwrap();
    let key = format!("purge:{org}");
    let deadline = chrono::Utc::now() + Duration::from_secs(30);
    let turn = memstore::writer::Turn::acquire(&store, &key, deadline).await;
    let turn = turn.unwrap();
    let begins = Event::new("svc:platform", "org.cleared", "acme");
    store.append_directory(&[begins]).await.unwrap();
    let during = now().await;
    let said = write(
        writer.clone(),
        org.clone(),
        "usage_days",
        "xqduring",
        during,
    )
    .await;
    let why = said
        .expect_err("kept in a table the clear takes")
        .to_string();
    assert!(why.contains("being cleared"), "{why}");
    turn.finish().await;
    write(writer, org, "usage_days", "xqduring", during)
        .await
        .unwrap();
}

/// Nothing written to an org as it was deleted outlives it: a write held before its text is stored, one begun after the
/// delete by a server that holds the org's tables, and what a writer that was killed left, which the delete run again
/// takes, the org's and its teams' alike. Names that begin like the org's keep every file. While a delete looks at the
/// folders nobody can make the org again; a memory that a server a few seconds behind makes there meanwhile stays, and
/// the delete says it isn't finished. A write refused as the org was made again leaves its text, which the new org may
/// share, and which goes when that is deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_org_leaves_no_text_of_a_write_under_way() {
    use memstore::people::directory::{Change, apply};
    if !crate::own_process("offboarding::a_deleted_org_leaves_no_text_of_a_write_under_way") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let hold = dir.path().join("before");
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        let set = format!("pause_before_bodies={}", hold.display());
        std::env::set_var("AMPUP_MEMORY_TEST", set);
    }
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let served = sends_again(&store.catalog(), &store);
    let behind = sends_again(&store.catalog(), &store);
    let (deletes, writer) = (Store::new(served.clone()), Store::new(behind.clone()));
    let operator = Actor {
        user: "svc:platform".into(),
        superuser: true,
        ..Default::default()
    };
    let change = async |c: Value| {
        let c: Change = serde_json::from_value(c).unwrap();
        apply(&deletes, &operator, &c).await
    };
    let make = |org: &str| json!({"op": "create_org", "org": org});
    let delete = |org: &str| json!({"op": "delete_org", "org": org, "confirm": org});
    let note = |tag: &str| Episode::new(&format!("note:{tag}"), tag.as_bytes(), &["*"]);
    let save = async |s: &Store, scope: &Scope, tag: &str| {
        s.commit(scope, "test", &[note(tag)], &[]).await
    };
    let left = |tag: &str| files_with(dir.path(), tag);
    let (acme, core) = (
        Scope::org("acme").unwrap(),
        Scope::team("acme", "core").unwrap(),
    );
    let folder = |ns: String| {
        let ledger = dir.path().join("warehouse").join("memory_system");
        assert!(ledger.join("ledger").is_dir(), "the folders are elsewhere");
        ledger.with_file_name(ns)
    };
    let killed = |scope: &Scope, tag: &str| {
        let bodies = folder(scope.namespace()).join("episodes/bodies");
        std::fs::create_dir_all(&bodies).unwrap();
        std::fs::write(bodies.join(tag), tag).unwrap();
    };

    // Orgs and teams whose names begin like acme's, and a file of each that no table names.
    for org in ["acme", "acme2", "acme_x"] {
        change(make(org)).await.unwrap();
        for team in ["core", "core2"] {
            change(json!({"op": "create_team", "org": org, "team": team}))
                .await
                .unwrap();
        }
    }
    let near = [
        Scope::org("acme2").unwrap(),
        Scope::team("acme2", "core").unwrap(),
        Scope::org("acme_x").unwrap(),
        Scope::team("acme_x", "core").unwrap(),
    ];
    for scope in &near {
        save(&store, scope, "xqnear").await.unwrap();
        killed(scope, "xqnearfile");
    }
    let nearby = || (left("xqnear").len(), left("xqnearfile").len());
    let all = nearby();
    assert_eq!(all.1, near.len());
    // A team deleted from the directory before the org is, its memory kept.
    save(&store, &core, "xqcore").await.unwrap();
    change(json!({"op": "delete_team", "org": "acme", "team": "core"}))
        .await
        .unwrap();

    // Held before its text is stored, and one begun after.
    save(&writer, &acme, "xqfirst").await.unwrap();
    let begin = |tags: &[&str]| {
        let _ = std::fs::remove_file(hold.with_extension("reached"));
        std::fs::write(&hold, "").unwrap();
        let records: Vec<Episode> = tags.iter().map(|t| note(t)).collect();
        let (w, scope) = (writer.clone(), acme.clone());
        tokio::spawn(async move { w.commit(&scope, "test", &records, &[]).await })
    };
    let held = async |write: &tokio::task::JoinHandle<_>| {
        let began = Instant::now();
        while !hold.with_extension("reached").exists() {
            assert!(
                !write.is_finished() && began.elapsed() < Duration::from_secs(10),
                "a write never got to its text"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let write = begin(&["xqheld"]);
    held(&write).await;
    change(delete("acme")).await.unwrap();
    std::fs::remove_file(&hold).unwrap();
    assert!(write.await.unwrap().is_err(), "saved to a deleted org");
    let refused = save(&writer, &acme, "xqafter").await;
    assert!(refused.is_err(), "saved to a deleted org");
    for tag in ["xqfirst", "xqcore", "xqheld", "xqafter"] {
        assert_eq!(left(tag), Vec::<PathBuf>::new(), "{tag}");
    }

    // What killed writers left, in a deleted team's folder too: the delete run again takes it, and until it is done
    // the name is nobody's.
    for (scope, tag) in [(&acme, "xqkilled"), (&core, "xqkilledcore")] {
        killed(scope, tag);
    }
    let looks = |catalog: &DemoteMidForget| {
        let (reached, at) = tokio::sync::oneshot::channel();
        let (go, held) = tokio::sync::oneshot::channel();
        let ns = NamespaceIdent::new(acme.namespace());
        *catalog.absent.lock().unwrap() = Some(Held {
            ns,
            reached,
            go: held,
        });
        (at, go)
    };
    let looked = async |mut at: tokio::sync::oneshot::Receiver<()>,
                        by: tokio::task::AbortHandle| {
        while at.try_recv().is_err() {
            assert!(!by.is_finished(), "it ended and never asked the catalog");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let again = || {
        let (s, by) = (deletes.clone(), operator.clone());
        let c: Change = serde_json::from_value(delete("acme")).unwrap();
        tokio::spawn(async move { apply(&s, &by, &c).await })
    };
    let (at, go) = looks(&served);
    let run = again();
    looked(at, run.abort_handle()).await;
    for c in [
        make("acme"),
        json!({"op": "create_workspace", "org": "acme"}),
    ] {
        let e = change(c).await.expect_err("made while it is deleted");
        assert!(format!("{e:#}").contains("isn't purged yet"), "{e:#}");
    }
    go.send(()).unwrap();
    let said = run.await.unwrap().unwrap();
    assert!(said.iter().any(|e| e.op == "org.purged"), "{said:?}");
    for tag in ["xqkilled", "xqkilledcore"] {
        assert_eq!(left(tag), Vec::<PathBuf>::new(), "{tag}");
    }
    assert_eq!(nearby(), all, "another org's or team's files went");

    // A memory there again between the look and the delete.
    killed(&acme, "xqkilledtoo");
    let (at, go) = looks(&served);
    let run = again();
    looked(at, run.abort_handle()).await;
    let lagging = Store::new(store.catalog());
    made_by_an_older_server(&store.catalog(), &acme).await;
    save(&lagging, &acme, "xqbehind").await.unwrap();
    let there = left("xqbehind").len();
    go.send(()).unwrap();
    assert!(run.await.unwrap().is_err(), "said it was finished");
    assert_eq!(left("xqbehind").len(), there, "a memory in use was emptied");
    change(delete("acme")).await.unwrap();
    for tag in ["xqkilledtoo", "xqbehind"] {
        assert_eq!(left(tag), Vec::<PathBuf>::new(), "{tag}");
    }

    // A server that still has the deleted org's tables asks for a save to the new one again, until it reads the
    // directory again (`AMPUP_MEMORY_MAX_STALENESS_MS`).
    let resent = async |s: &Store, tag: &str| {
        let began = Instant::now();
        while let Err(e) = save(s, &acme, tag).await {
            let again = format!("{e:#}").contains("Send it again");
            assert!(again && began.elapsed() < Duration::from_secs(10), "{e:#}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    // Made again while a write is held: refused, and the new org keeps its own copy of the same text.
    change(make("acme")).await.unwrap();
    resent(&writer, "xqsecond").await;
    let write = begin(&["xqshared", "xqalone"]);
    held(&write).await;
    change(delete("acme")).await.unwrap();
    change(make("acme")).await.unwrap();
    std::fs::rename(&hold, hold.with_extension("off")).unwrap();
    save(&store, &acme, "xqshared").await.unwrap();
    let refused = write.await.unwrap();
    assert!(refused.is_err(), "saved to the org made since");
    let id = note("xqshared").episode_id;
    let text = store.stored_body(&acme, &id).await.unwrap();
    assert_eq!(text.as_deref(), Some(&b"xqshared"[..]));
    let read = Store::new(store.catalog())
        .current_episodes(&acme)
        .await
        .unwrap();
    assert_eq!(read.len(), 1, "the old org's record is the new one's");
    assert_eq!(left("xqalone").len(), 1);
    change(delete("acme")).await.unwrap();
    for tag in ["xqsecond", "xqshared", "xqalone"] {
        assert_eq!(left(tag), Vec::<PathBuf>::new(), "{tag}");
    }

    // Made again just as a write that failed asks whether the tables are gone, the second time, which is for its text:
    // the new org's copy of it stays.
    change(make("acme")).await.unwrap();
    resent(&writer, "xqthird").await;
    let write = begin(&["xqraced"]);
    held(&write).await;
    change(delete("acme")).await.unwrap();
    let (at, go) = looks(&behind);
    std::fs::remove_file(&hold).unwrap();
    looked(at, write.abort_handle()).await;
    let (again, last) = looks(&behind);
    go.send(()).unwrap();
    looked(again, write.abort_handle()).await;
    change(make("acme")).await.unwrap();
    resent(&store, "xqraced").await;
    last.send(()).unwrap();
    assert!(write.await.unwrap().is_err(), "saved to a deleted org");
    let id = note("xqraced").episode_id;
    let text = store.stored_body(&acme, &id).await.unwrap();
    assert_eq!(text.as_deref(), Some(&b"xqraced"[..]));
    assert_eq!(nearby(), all, "another org's or team's files went");
}

/// A table renamed aside while a commit fails is no deleted memory: put back, it has every record it had, a record the
/// commit was to narrow and one of an append that landed and lost its answer among them, each with its text.
#[tokio::test(flavor = "multi_thread")]
async fn a_table_renamed_aside_keeps_what_a_failed_commit_wrote() {
    use futures::TryStreamExt as _;
    if !crate::own_process("offboarding::a_table_renamed_aside_keeps_what_a_failed_commit_wrote") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let hold = dir.path().join("before");
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        let set = format!("pause_before_bodies={}", hold.display());
        std::env::set_var("AMPUP_MEMORY_TEST", set);
    }
    let store = crate::local_store(dir.path()).await;
    let acme = Scope::org("acme").unwrap();
    for scope in [&Scope::Org, &acme] {
        store.ensure_scope(scope).await.unwrap();
    }
    let note = |tag: &str| Episode::new(&format!("note:{tag}"), tag.as_bytes(), &["*"]);
    let ns = NamespaceIdent::new(acme.namespace());
    let table = TableIdent::new(ns, memstore::EPISODES.into());
    let put_back = async || {
        let catalog = store.catalog();
        catalog
            .rename_table(&set_aside(&table), &table)
            .await
            .unwrap();
    };

    let kept = note("xqkept");
    store
        .commit(&acme, "test", std::slice::from_ref(&kept), &[])
        .await
        .unwrap();
    let writer = Store::new(store.catalog());
    let stored = writer.current_episodes(&acme).await.unwrap()[&kept.episode_id].clone();
    let narrowed = Episode {
        acl: vec!["user:bea@acme.com".into()],
        recorded_at: stored.recorded_at.map(|t| t + 1),
        body: vec![],
        ..stored
    };
    std::fs::write(&hold, "").unwrap();
    let (w, scope, new) = (writer.clone(), acme.clone(), note("xqnew"));
    let write = tokio::spawn(async move {
        w.commit_checked(
            &scope,
            "test",
            &[new],
            &[narrowed],
            &|_| true,
            None,
            &|_| true,
        )
        .await
    });
    let began = Instant::now();
    while !hold.with_extension("reached").exists() {
        assert!(
            began.elapsed() < Duration::from_secs(20),
            "it never got to its text"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let catalog = store.catalog();
    catalog
        .rename_table(&table, &set_aside(&table))
        .await
        .unwrap();
    std::fs::rename(&hold, hold.with_extension("off")).unwrap();
    assert!(
        write.await.unwrap().is_err(),
        "committed to a table that isn't there"
    );
    put_back().await;
    let text = store.stored_body(&acme, &kept.episode_id).await.unwrap();
    assert_eq!(
        text.as_deref(),
        Some(&b"xqkept"[..]),
        "a stored record lost its text"
    );

    let served = sends_again(&store.catalog(), &store);
    *served.aside.lock().unwrap() = Some(table.clone());
    let landed = note("xqlanded");
    let late = Store::new(served.clone());
    late.commit(&acme, "test", std::slice::from_ref(&landed), &[])
        .await
        .expect_err("the table isn't there");
    assert!(served.aside.lock().unwrap().is_none(), "no answer was lost");
    put_back().await;
    let read = store.catalog().load_table(&table).await.unwrap();
    let read = read.scan().build().unwrap().to_arrow().await.unwrap();
    let read: Vec<arrow_array::RecordBatch> = read
        .try_collect()
        .await
        .expect("a file the table names is gone");
    let ids: Vec<String> = read
        .iter()
        .flat_map(|b| memstore::strings(b, "episode_id"))
        .collect();
    assert!(ids.contains(&kept.episode_id) && ids.contains(&landed.episode_id));
    let text = store.stored_body(&acme, &landed.episode_id).await.unwrap();
    assert_eq!(
        text.as_deref(),
        Some(&b"xqlanded"[..]),
        "a landed record lost its text"
    );
}

/// A commit held up between putting its bodies and landing puts them again once they are old, though they are there, and
/// leaves them alone while they are fresh.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_puts_its_bodies_again_once_they_are_old() {
    if !crate::own_process("offboarding::a_commit_puts_its_bodies_again_once_they_are_old") {
        return;
    }
    for (tag, fresh, put_again) in [("xqfresh", 3600, false), ("xqold", 0, true)] {
        // One each: a task of the first store may still hold its directory's lock when the second opens.
        let dir = tempfile::tempdir().unwrap();
        let rows = dir.path().join("rows");
        // SAFETY: this test runs in a process of its own (`own_process`), and no commit is under way here.
        unsafe {
            let set = format!(
                "pause_after_rows={};bodies_fresh_secs={fresh}",
                rows.display()
            );
            std::env::set_var("AMPUP_MEMORY_TEST", set);
        }
        let store = crate::local_store(dir.path()).await;
        let acme = Scope::org("acme").unwrap();
        for scope in [&Scope::Org, &acme] {
            store.ensure_scope(scope).await.unwrap();
        }
        let record = Episode::new(&format!("note:{tag}"), tag.as_bytes(), &["*"]);
        let table = store.write_target(&acme.namespace(), "episodes").await;
        let table = table.unwrap();
        let body = format!(
            "{}/bodies/{}",
            table.metadata().location(),
            record.episode_id
        );
        let _ = std::fs::remove_file(rows.with_extension("reached"));
        std::fs::write(&rows, "").unwrap();
        let (writer, scope, sent) = (store.clone(), acme.clone(), record.clone());
        let writes = tokio::spawn(async move { writer.commit(&scope, "test", &[sent], &[]).await });
        let began = Instant::now();
        while !rows.with_extension("reached").exists() {
            assert!(
                !writes.is_finished() && began.elapsed() < Duration::from_secs(10),
                "{tag}: the commit never got to {}",
                rows.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Stands for the body as it was put, so a second put shows.
        let marked = table.file_io().new_output(&body).unwrap();
        marked.write(Bytes::from("as it was")).await.unwrap();
        std::fs::remove_file(&rows).unwrap();
        writes.await.unwrap().unwrap();
        let now = table.file_io().new_input(&body).unwrap();
        let want = if put_again { tag } else { "as it was" };
        assert_eq!(now.read().await.unwrap(), Bytes::from(want), "{tag}");
    }
}

/// A server on each of `catalogs`, up, all sharing `store`'s index: their addresses.
async fn servers(store: &Store, issuer: &str, catalogs: Vec<Arc<dyn Catalog>>) -> Vec<String> {
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let mut urls = vec![];
    for catalog in catalogs {
        let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
            .unwrap()
            .allow_local_issuers()
            .with_oidc(
                OidcConfig::discover(issuer, vec![CLIENT_ID.into()])
                    .await
                    .unwrap(),
            );
        let (listener, port) = bound();
        tokio::spawn(serve_with(
            port,
            Scope::Org,
            vec![],
            Options {
                listener: Some(listener),
                catalog: Some(catalog),
                index_base: Some(store.index_base().to_string()),
                token_auth: Some(token_auth),
                ..Default::default()
            },
        ));
        let url = format!("http://127.0.0.1:{port}");
        let up = Instant::now();
        while reqwest::get(&url).await.is_err() {
            assert!(up.elapsed() < Duration::from_secs(30), "no server came up");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        urls.push(url);
    }
    urls
}

/// An import that makes a purged team again deletes what is under the name first, as `create_team` does, and only then:
/// - t1, purged and written to since by a server that lags, starts with none of that;
/// - t2, made again after its purge and deleted keeping its memory, has it back;
/// - t3, made again after its purge and there, keeps its memory;
/// - t4, whose memory can't be deleted now, is left out: the answer says so, the rest applies, and the next import
///   makes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_empties_a_purged_name_before_it_makes_the_team() {
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    std::fs::create_dir_all(&warehouse).unwrap();
    let in_files = |tag: &str| files_with(&warehouse, tag);
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let served = Arc::new(DemoteMidForget {
        aside: Default::default(),
        inner: catalog.clone(),
        store: store.clone(),
        armed: Default::default(),
        rewrite: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        made: Default::default(),
        dropped: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        resends: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    });
    let url = servers(&store, &issuer, vec![served.clone()])
        .await
        .remove(0);
    let s = url.as_str();
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    let alice = id_token(&issuer, "alice@acme.com");
    let make = async |t: &str| {
        admin(s, json!({"op": "create_team", "org": "acme", "team": t})).await;
        let c = json!({"op": "add_to_team", "org": "acme", "team": t, "users": ["alice@acme.com"]});
        admin(s, c).await;
    };
    for t in ["t1", "t2", "t3", "t4"] {
        make(t).await;
        let c = json!({"op": "purge_team", "org": "acme", "team": t, "confirm": t});
        admin(s, c).await;
    }
    let lagging = Store::new(catalog.clone());
    for t in ["t1", "t4"] {
        let scope = Scope::team("acme", t).unwrap();
        // A server of this release makes no tables under a purged name.
        let refused = format!("{:#}", lagging.ensure_scope(&scope).await.unwrap_err());
        assert!(refused.contains(memstore::retry::DELETED), "{refused}");
        let ns = NamespaceIdent::new(scope.namespace());
        assert!(!catalog.namespace_exists(&ns).await.unwrap(), "{t}");
        made_by_an_older_server(&catalog, &scope).await;
        let late = Episode::new("notes", format!("xqlate{t} an old note").as_bytes(), &["*"]);
        lagging.commit(&scope, "test", &[late], &[]).await.unwrap();
    }
    for t in ["t2", "t3"] {
        make(t).await;
        let text = format!("xqkept{t} a note of the team");
        remember(s, &format!("?org=acme&team={t}"), &alice, &text).await;
    }
    admin(s, json!({"op": "delete_team", "org": "acme", "team": "t2"})).await;

    let import = json!({"op": "sync", "org": "acme", "keep_absent": false, "members": [
        {"user": "alice@acme.com", "role": "admin", "teams": ["t2", "t3", "t4"]},
        {"user": "carol@acme.com", "role": "member", "teams": ["t1", "t2", "t3", "t4"]}]});
    let t4 = Scope::team("acme", "t4").unwrap();
    *served.refuses.lock().unwrap() = Some(NamespaceIdent::new(t4.namespace()));
    let said = admin(s, import.clone()).await;
    assert_eq!(
        in_files("xqlatet1"),
        Vec::<PathBuf>::new(),
        "t1 made again by an import holds what was written after its purge"
    );
    for t in ["t2", "t3"] {
        assert!(
            !in_files(&format!("xqkept{t}")).is_empty(),
            "an import deleted {t}'s memory"
        );
    }
    let left = said["left_out"].as_array().map_or(vec![], |l| {
        l.iter().map(|l| l["team"].as_str().unwrap()).collect()
    });
    assert_eq!(left, ["t4"], "{said}");
    assert!(!said.to_string().contains("remove"), "{said}");
    let now = Directory::fresh(&store).await.unwrap();
    let teams = &now.orgs["acme"].teams;
    assert!(
        ["t1", "t2", "t3"]
            .iter()
            .all(|t| teams[*t].contains("carol@acme.com"))
    );
    assert!(!teams.contains_key("t4"));

    let said = admin(s, import).await;
    assert!(said["left_out"].is_null(), "{said}");
    let now = Directory::fresh(&store).await.unwrap();
    assert!(now.orgs["acme"].teams["t4"].contains("carol@acme.com"));
    assert_eq!(in_files("xqlatet4"), Vec::<PathBuf>::new());
}

/// What a server holds in its memory of a team or an org is that one's alone: once its name is purged and made again,
/// neither the server that made it nor another serves any of it to who joined since, whatever is still stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_server_holds_of_a_purged_name_is_not_served_once_it_is_made_again() {
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    std::fs::create_dir_all(&warehouse).unwrap();
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let urls = servers(&store, &issuer, vec![catalog.clone(), catalog.clone()]).await;
    let (a, b) = (urls[0].as_str(), urls[1].as_str());
    for (org, admin_) in [("acme", "alice@acme.com"), ("globex", "gary@globex.com")] {
        let c = json!({"op": "create_org", "org": org, "admin": admin_});
        admin(a, c).await;
    }
    admin(a, json!({"op": "create_team", "org": "acme", "team": "t1"})).await;
    let c = json!({"op": "add_to_team", "org": "acme", "team": "t1", "users": ["alice@acme.com"]});
    admin(a, c).await;
    let c = json!({"op": "invite", "org": "acme", "members": [{"user": "carol@acme.com"}]});
    admin(a, c).await;
    let (t1, globex) = (
        Scope::team("acme", "t1").unwrap(),
        Scope::org("globex").unwrap(),
    );
    let team_note = seed(&store, &t1, "xqoldteam").await;
    let org_note = seed(&store, &globex, "xqoldorg").await;
    index(&store, &[t1.clone(), globex.clone()]).await;
    let (alice, carol) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "carol@acme.com"),
    );
    let gary = id_token(&issuer, "gary@globex.com");
    let team = "?org=acme&team=t1";
    for s in [a, b] {
        for (sel, who, id, tag) in [
            (team, &alice, &team_note, "xqoldteam"),
            ("?org=globex", &gary, &org_note, "xqoldorg"),
        ] {
            until(s, sel, who, &[id], "held", |r| {
                r.as_ref().is_some_and(|r| r.contains(tag))
            })
            .await;
        }
    }

    // Read by `who` from the first moment they are let in, and until what is behind the first reads has caught up.
    let none_of = async |s: &str, sel: &str, who: &str, id: &str, tag: &str| {
        let t = Instant::now();
        let mut let_in = None;
        while let_in.is_none_or(|at: Instant| at.elapsed() < Duration::from_secs(4)) {
            if let Some(r) = reads(s, sel, who, &[id]).await {
                assert!(!r.contains(tag), "{sel}: {r}");
                let_in.get_or_insert_with(Instant::now);
            }
            assert!(t.elapsed() < Duration::from_secs(60), "{sel}: never let in");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let export = async |s: &str, org: &str| {
        admin(s, json!({"op": "export_org", "org": org}))
            .await
            .to_string()
    };
    // The org is deleted and its name taken again through one server, the other left alone since.
    let c = json!({"op": "delete_org", "org": "globex", "confirm": "globex"});
    admin(a, c).await;
    let c = json!({"op": "create_org", "org": "globex", "admin": "gina@globex.com"});
    admin(a, c).await;
    let gina = id_token(&issuer, "gina@globex.com");
    for s in [b, a] {
        none_of(s, "?org=globex", &gina, &org_note, "xqoldorg").await;
        assert!(!export(s, "globex").await.contains("xqoldorg"));
    }

    // t1 is purged and made again in the directory alone, by a writer that deletes nothing stored under the name.
    let ev = |op: &str, user: Option<&str>| {
        let mut e = Event::new("svc:platform", op, "acme");
        e.team = Some("t1".into());
        e.user = user.map(String::from);
        e
    };
    store
        .append_directory(&[ev("team.delete", None), ev("team.purged", None)])
        .await
        .unwrap();
    store
        .append_directory(&[
            ev("team.create", None),
            ev("team.add", Some("carol@acme.com")),
        ])
        .await
        .unwrap();
    for s in [a, b] {
        none_of(s, team, &carol, &team_note, "xqoldteam").await;
        assert!(!export(s, "acme").await.contains("xqoldteam"));
        let id = remember(s, team, &carol, "xqnewteam a note of the owner").await;
        until(s, team, &carol, &[&id], "the new team's own note", |r| {
            r.as_ref()
                .is_some_and(|r| r.contains("xqnewteam") && !r.contains("xqoldteam"))
        })
        .await;
        assert!(!export(s, "acme").await.contains("xqoldteam"));
    }
}

/// What is stored while an erasure runs stays: a trace that arrives after the erasure read which records are stored, with
/// its spans, calls, scores, feedback and list items. Every row citing the erased record goes, one written as late too,
/// and so does one that cited a record erased before: with the next purge, where another job merged its file meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn an_erasure_keeps_a_trace_stored_while_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let acme = Scope::org("acme").unwrap();
    for scope in [&Scope::Org, &acme] {
        store.ensure_scope(scope).await.unwrap();
    }
    let trace = |tag: &str| Episode::new(&format!("trace:{tag}"), tag.as_bytes(), &["*"]);
    let write = async |tag: &str, e: &Episode| {
        let (id, tag, trace) = (e.episode_id.clone(), tag.to_string(), "ab".repeat(16));
        let span = memstore::otel_spans::SpanRow {
            trace_id: trace.clone().into(),
            span_id: format!("{tag}span").into(),
            episode: id.clone().into(),
            span: "{}".into(),
            ..Default::default()
        };
        store.write_otel_spans(&acme, &[span]).await.unwrap();
        let call = memstore::otel_calls::CallRow {
            call_id: format!("{tag}call").into(),
            episode: id.clone().into(),
            ..Default::default()
        };
        store.write_otel_calls(&acme, &[call]).await.unwrap();
        let score = memstore::otel_scores::ScoreRow {
            trace_id: trace.clone(),
            rule: format!("{tag}score"),
            episodes: vec![id.clone()],
            ..Default::default()
        };
        store.write_otel_scores(&acme, &[score]).await.unwrap();
        let said = memstore::otel_feedback::FeedbackRow {
            feedback_id: format!("{tag}said"),
            trace_id: trace.clone(),
            episodes: vec![id.clone()],
            ..Default::default()
        };
        store.write_otel_feedback(&acme, &[said]).await.unwrap();
        let item = memstore::otel_lists::ListRow {
            row_id: format!("{tag}item"),
            trace_id: trace,
            episodes: vec![id],
            ..Default::default()
        };
        store.write_otel_lists(&acme, &[item]).await.unwrap();
    };
    let left = |tag: &str| -> Vec<&str> {
        ["span", "call", "score", "said", "item"]
            .into_iter()
            .filter(|of| !files_with(dir.path(), &format!("{tag}{of}")).is_empty())
            .collect()
    };
    let all = ["span", "call", "score", "said", "item"];
    let (erased, stays, before) = (trace("xqerased"), trace("xqstays"), trace("xqbefore"));
    let two = [erased.clone(), stays.clone()];
    store.commit(&acme, "test", &two, &[]).await.unwrap();
    // The last one's record was erased before, so nothing holds it; its rows came late then.
    for (tag, e) in [
        ("xqerased", &erased),
        ("xqstays", &stays),
        ("xqbefore", &before),
    ] {
        write(tag, e).await;
        assert_eq!(left(tag), all, "{tag}");
    }
    let target = AclTarget::Episode(erased.episode_id.clone());
    store
        .retract_episodes(&acme, "test", &target)
        .await
        .unwrap();
    let mut plan = store.purge_plan(&acme, Duration::ZERO).await.unwrap();
    assert_eq!(plan.as_ref().map(|p| p.episodes()), Some(1));
    let quiet = &|_: &str| {};
    for table in memstore::offboard::ERASED_TABLES {
        store
            .rewrite_in(Some(&acme), table, false, plan.as_mut(), quiet)
            .await
            .unwrap();
        if table == memstore::QA_LOG {
            // What is stored has been read by now: a new trace, and more rows citing the erased record.
            let new = trace("xqnew");
            let one = std::slice::from_ref(&new);
            store.commit(&acme, "test", one, &[]).await.unwrap();
            write("xqnew", &new).await;
            write("xqlate", &erased).await;
            // The spans' files, old and new, are merged into one before the erasure comes to them.
            let merged = store.compact_tail(&acme, "otel_spans", u64::MAX, 2).await;
            assert!(merged.unwrap().is_some(), "nothing merged");
        }
    }
    assert_eq!(left("xqnew"), all, "stored while the erasure ran");
    assert_eq!(left("xqstays"), all);
    for tag in ["xqerased", "xqlate"] {
        assert_eq!(left(tag), Vec::<&str>::new(), "{tag}");
    }
    assert_eq!(left("xqbefore"), ["span"], "all but the merged one");
    let next = trace("xqnext");
    let one = std::slice::from_ref(&next);
    store.commit(&acme, "test", one, &[]).await.unwrap();
    let target = AclTarget::Episode(next.episode_id.clone());
    store
        .retract_episodes(&acme, "test", &target)
        .await
        .unwrap();
    store.purge_retracted_in(&acme.namespace()).await.unwrap();
    assert_eq!(left("xqbefore"), Vec::<&str>::new(), "the purge after it");
    assert_eq!(left("xqnew"), all, "the purge after it");
    assert_eq!(left("xqstays"), all, "the purge after it");
}

/// A team's purge is one server's at a time ([`memstore::team_purge`]), and never of a team made since:
/// - two admins make a purged team again at once, through two servers, and one writes a note there as soon as it is
///   made: the other's request, stopped just before it deletes what is under the name, takes nothing of it;
/// - a purge that stopped partway is finished by the nightly retry, which the org's audit says, and no one makes the
///   team before; one still running is left alone;
/// - a team deleted keeping its memory is no purge's to finish, the retry's or an admin's asked for again, whatever was
///   purged under its name before;
/// - what is under a purged name with no purge under way is only counted, unless asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_team_made_again_during_its_purge_keeps_what_is_written_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    std::fs::create_dir_all(&warehouse).unwrap();
    let in_files = |tag: &str| files_with(&warehouse, tag);
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let through = || {
        Arc::new(DemoteMidForget {
            aside: Default::default(),
            inner: catalog.clone(),
            store: store.clone(),
            armed: Default::default(),
            rewrite: Default::default(),
            leaves: Default::default(),
            panics: Default::default(),
            compacts: Default::default(),
            holds: Default::default(),
            refuses: Default::default(),
            stalls: Default::default(),
            late: Default::default(),
            made: Default::default(),
            dropped: Default::default(),
            gone: Default::default(),
            absent: Default::default(),
            after: Default::default(),
            waits: Default::default(),
            loses: Default::default(),
            resends: Default::default(),
            before: Default::default(),
            fails: Default::default(),
            unheard: Default::default(),
        })
    };
    let (served, other) = (through(), through());
    let urls = servers(&store, &issuer, vec![served.clone(), other.clone()]).await;
    let (a, b) = (urls[0].as_str(), urls[1].as_str());
    admin(
        b,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    let alice = id_token(&issuer, "alice@acme.com");
    let create = |t: &str| json!({"op": "create_team", "org": "acme", "team": t});
    let purge = |t: &str| json!({"op": "purge_team", "org": "acme", "team": t, "confirm": t});
    let ns = |t: &str| NamespaceIdent::new(Scope::team("acme", t).unwrap().namespace());
    let note = async |t: &str, text: &str| {
        let c = json!({"op": "add_to_team", "org": "acme", "team": t, "users": ["alice@acme.com"]});
        admin(b, c).await;
        remember(b, &format!("?org=acme&team={t}"), &alice, text).await
    };
    let night = || chrono::Utc::now() + Duration::from_secs(600);

    // Two requests make a purged name a team again, admins' or an import's; the first is held as it is about to delete
    // what is under the name.
    let import = |t: &str| {
        json!({"op": "sync", "org": "acme", "keep_absent": true, "members": [
            {"user": "alice@acme.com", "role": "admin", "teams": ["t1", "t4", t]}]})
    };
    for (t, one, other) in [
        ("t1", create("t1"), create("t1")),
        ("t4", import("t4"), create("t4")),
        ("t5", create("t5"), import("t5")),
    ] {
        let tag = format!("xqraced{t}");
        admin(b, create(t)).await;
        admin(b, purge(t)).await;
        made_by_an_older_server(&catalog, &Scope::team("acme", t).unwrap()).await;
        let (reached, about_to) = tokio::sync::oneshot::channel();
        let (go, held) = tokio::sync::oneshot::channel();
        *served.holds.lock().unwrap() = Some(Held {
            ns: ns(t),
            reached,
            go: held,
        });
        let first = tokio::spawn({
            let a = a.to_string();
            async move { admin_as(&a, ADMIN_KEY, one).await }
        });
        about_to.await.unwrap();
        // The purge under way is no night's to finish.
        let r = memstore::team_purge::retry(&store, true, night())
            .await
            .unwrap();
        assert_eq!((r.finished.len(), r.running), (0, 1), "{t}: {r:?}");
        let (second, said) = admin_as(b, ADMIN_KEY, other).await;
        let waits = said.contains("still being deleted");
        let id = if second == 200 && !waits {
            let id = note(t, &format!("{tag} the {t} note")).await;
            go.send(()).unwrap();
            first.await.unwrap();
            id
        } else {
            // An import goes on without the team; making it is refused for now.
            let as_import = t == "t5";
            assert!(
                waits && second == if as_import { 200 } else { 503 },
                "{t}: {second} {said}"
            );
            go.send(()).unwrap();
            let (status, said) = first.await.unwrap();
            assert!(status == 200 && !said.contains("left_out"), "{t}: {said}");
            let id = note(t, &format!("{tag} the {t} note")).await;
            let (status, said) = admin_as(b, ADMIN_KEY, create(t)).await;
            assert!(status == 403 && said.contains("already exists"), "{said}");
            id
        };
        assert!(!in_files(&tag).is_empty(), "{t}'s note was deleted");
        until(
            b,
            &format!("?org=acme&team={t}"),
            &alice,
            &[&id],
            "the team two requests made at once",
            |r| r.as_ref().is_some_and(|r| r.contains(&tag)),
        )
        .await;
    }

    // A purge that stops partway: t2 is out of the directory, its note still in its files.
    admin(b, create("t2")).await;
    note("t2", "xqstopped the t2 note").await;
    *served.refuses.lock().unwrap() = Some(ns("t2"));
    let (status, said) = admin_as(a, ADMIN_KEY, purge("t2")).await;
    assert_ne!(status, 200, "{said}");
    let t2 = Scope::team("acme", "t2").unwrap();
    assert!(catalog.namespace_exists(&ns("t2")).await.unwrap());
    // An import that names t2 while its purge runs elsewhere does the rest and says so: no one leaves t1 or the org.
    let import = json!({"op": "sync", "org": "acme", "keep_absent": false, "members": [
        {"user": "alice@acme.com", "role": "admin", "teams": ["t1", "t2", "t4", "t5"]},
        {"user": "carol@acme.com", "role": "member", "teams": ["t2", "t3"]}]});
    let turn = memstore::writer::Turn::acquire(&store, &format!("purge:{t2}"), night())
        .await
        .unwrap();
    let said = admin(b, import.clone()).await;
    assert_eq!(said["left_out"][0]["team"], "t2", "{said}");
    assert!(!said.to_string().contains("remove"), "{said}");
    // And a dry run says the same: it doesn't show the team as one it would make.
    let mut dry = import.clone();
    dry["dry_run"] = json!(true);
    let said = admin(b, dry).await;
    assert_eq!(said["left_out"][0]["team"], "t2", "{said}");
    assert_eq!(said["changes"], json!([]), "{said}");
    turn.finish().await;
    let now = memstore::people::directory::Directory::fresh(&store)
        .await
        .unwrap();
    let acme = &now.orgs["acme"];
    assert!(acme.teams["t1"].contains("alice@acme.com"));
    assert!(acme.teams["t3"].contains("carol@acme.com") && !acme.teams.contains_key("t2"));
    // t1, purged once, made again and deleted keeping its memory: not the retry's.
    admin(b, json!({"op": "delete_team", "org": "acme", "team": "t1"})).await;
    let r = memstore::team_purge::retry(&store, true, night())
        .await
        .unwrap();
    assert_eq!(r.finished, std::slice::from_ref(&t2), "{r:?}");
    assert!(!catalog.namespace_exists(&ns("t2")).await.unwrap());
    assert_eq!(in_files("xqstopped"), Vec::<PathBuf>::new());
    assert!(
        !in_files("xqracedt1").is_empty(),
        "the retry deleted a team's memory that was kept"
    );
    // Nor someone's who asks again for that purge to be finished.
    let finish =
        |t: &str| json!({"op": "finish_team_purge", "org": "acme", "team": t, "confirm": t});
    let (status, said) = admin_as(a, ADMIN_KEY, finish("t1")).await;
    assert!(
        !in_files("xqracedt1").is_empty(),
        "finishing a purge deleted a team's memory that was kept"
    );
    assert!(status == 409 && said.contains("team_not_purged"), "{said}");
    // One that stopped is finished so: nothing of its team's is left.
    admin(b, create("t9")).await;
    note("t9", "xqfinished the t9 note").await;
    *served.refuses.lock().unwrap() = Some(ns("t9"));
    assert_ne!(admin_as(a, ADMIN_KEY, purge("t9")).await.0, 200);
    let mut open = finish("t9");
    open["dry_run"] = json!(true);
    assert_eq!(admin(b, open.clone()).await["purging"], true);
    admin(b, finish("t9")).await;
    assert_eq!(in_files("xqfinished"), Vec::<PathBuf>::new());
    assert_eq!(admin(b, open).await["purging"], false);
    let audit = admin(b, json!({"op": "audit", "org": "acme", "since_secs": 3600})).await;
    assert!(
        audit.to_string().contains("purge team acme/t2, retried"),
        "{audit}"
    );

    // Written under t2's name after its purge: counted, and deleted once asked for.
    let lagging = Store::new(catalog.clone());
    made_by_an_older_server(&catalog, &t2).await;
    let left = Episode::new("notes", b"xqleftover the old t2 note", &["*"]);
    lagging.commit(&t2, "test", &[left], &[]).await.unwrap();
    let r = memstore::team_purge::retry(&store, false, night())
        .await
        .unwrap();
    assert_eq!((r.finished.len(), r.leftovers.len()), (0, 1), "{r:?}");
    assert!(!in_files("xqleftover").is_empty());
    let r = memstore::team_purge::retry(&store, true, night())
        .await
        .unwrap();
    assert_eq!(r.finished, std::slice::from_ref(&t2), "{r:?}");
    assert_eq!(in_files("xqleftover"), Vec::<PathBuf>::new());

    // The import makes t2 again, with nothing of what was written under its name after the purge.
    let lagging = Store::new(catalog.clone()); // with no copy of the tables purged
    made_by_an_older_server(&catalog, &t2).await;
    let left = Episode::new("notes", b"xqimported the old t2 note", &["*"]);
    lagging.commit(&t2, "test", &[left], &[]).await.unwrap();
    let said = admin(b, import).await;
    assert!(said["left_out"].is_null(), "{said}");
    assert_eq!(in_files("xqimported"), Vec::<PathBuf>::new());

    // A request that stalls past its lease while another takes the purge over. As a server that stopped beating for
    // too long: the lease has a newer epoch, and the other request can take it at once.
    let lose_lease = |t: &str| {
        let key = format!("purge:{}", Scope::team("acme", t).unwrap());
        let task = auth::hex(&sha2::Sha256::digest(key.as_bytes()));
        let dir = warehouse.join(format!("memory_system/_task-{task}"));
        let epochs = std::fs::read_dir(&dir).unwrap().filter_map(|f| {
            let name = f.unwrap().file_name().into_string().unwrap();
            name.strip_prefix("epoch-")?.parse::<u64>().ok()
        });
        let next = epochs.max().unwrap() + 1;
        let body = json!({"holder": "another", "at": 0, "released": true}).to_string();
        for f in ["beat", "epoch"] {
            std::fs::write(dir.join(format!("{f}-{next:020}")), &body).unwrap();
        }
    };
    let hold = |t: &str| {
        let (reached, about_to) = tokio::sync::oneshot::channel();
        let (go, held) = tokio::sync::oneshot::channel();
        let ns = ns(t);
        let held = Held {
            ns,
            reached,
            go: held,
        };
        (held, about_to, go)
    };
    let ask = |url: &str, req: Value| {
        let url = url.to_string();
        tokio::spawn(async move { admin_as(&url, ADMIN_KEY, req).await })
    };
    let purged_with_tables = async |t: &str| {
        admin(b, create(t)).await;
        admin(b, purge(t)).await;
        made_by_an_older_server(&catalog, &Scope::team("acme", t).unwrap()).await;
    };
    let there = async |t: &str| {
        let dir = memstore::people::directory::Directory::fresh(&store)
            .await
            .unwrap();
        dir.orgs["acme"].teams.contains_key(t)
    };

    // Stalled as it is about to delete; the other request makes the team. The first deletes nothing of it.
    purged_with_tables("t7").await;
    let (held, about_to, go) = hold("t7");
    *served.holds.lock().unwrap() = Some(held);
    let first = ask(a, create("t7"));
    about_to.await.unwrap();
    lose_lease("t7");
    // Until the first has seen it.
    tokio::time::sleep(memstore::writer::BEAT + Duration::from_secs(3)).await;
    admin(b, create("t7")).await;
    note("t7", "xqstalledt7 the t7 note").await;
    go.send(()).unwrap();
    let (status, said) = first.await.unwrap();
    assert!(
        !in_files("xqstalledt7").is_empty(),
        "a request without its lease deleted the new team's note"
    );
    assert!(status != 200 && there("t7").await, "{status} {said}");

    // Stalled once it has deleted, as it is about to make the team; the other request is a purge, held as it is about
    // to delete. The first makes no team: what was written in it would go with that purge.
    purged_with_tables("t8").await;
    let (held, about_to, go) = hold("t8");
    *served.stalls.lock().unwrap() = Some(held);
    let first = ask(a, create("t8"));
    about_to.await.unwrap();
    lose_lease("t8");
    made_by_an_older_server(&catalog, &Scope::team("acme", "t8").unwrap()).await;
    let (held, about_to, go_second) = hold("t8");
    *other.holds.lock().unwrap() = Some(held);
    let second = ask(b, purge("t8"));
    about_to.await.unwrap();
    go.send(()).unwrap();
    let (status, said) = first.await.unwrap();
    let made = there("t8").await;
    if made {
        note("t8", "xqstalledt8 the t8 note").await;
    }
    go_second.send(()).unwrap();
    let purged = second.await.unwrap();
    if !made {
        assert_eq!(status, 503, "{said}");
        assert_eq!(purged.0, 200, "{}", purged.1);
        admin(b, create("t8")).await;
        note("t8", "xqstalledt8 the t8 note").await;
    }
    assert!(
        !in_files("xqstalledt8").is_empty(),
        "a team made during another's purge lost its note"
    );
}

/// A delete by source of a record another server is sending again: its row is written once the delete has rewritten the
/// episodes, its text looked at before the delete takes it, and its ledger row comes `landed` before the delete's
/// last look or after the answer. The record goes, row and text. Where one is sent so in every pass, the answer counts it
/// and the next run takes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_by_source_leaves_no_record_without_its_text() {
    let limit = async |what: &str, r: tokio::sync::oneshot::Receiver<()>| {
        let r = tokio::time::timeout(Duration::from_secs(20), r).await;
        r.unwrap_or_else(|_| panic!("never came to {what}"))
            .unwrap()
    };
    let operator = Actor {
        user: "svc:platform".into(),
        superuser: true,
        ..Default::default()
    };
    let acme = Scope::org("acme").unwrap();
    let (mut seen, mut expected) = (vec![], vec![]);
    for (landed, with_fact, sends) in [
        (false, false, 1),
        (false, true, 1),
        (true, false, 1),
        (true, true, 1),
        (false, false, 3),
    ] {
        let what = format!("landed {landed}, with a fact {with_fact}, sent {sends} times");
        let dir = tempfile::tempdir().unwrap();
        let plain = crate::local_store(dir.path()).await;
        for scope in [&Scope::Org, &acme] {
            plain.ensure_scope(scope).await.unwrap();
        }
        let org = Event::new("test", "org.create", "acme");
        plain.append_directory(&[org]).await.unwrap();
        let wrapped = || {
            Arc::new(DemoteMidForget {
                aside: Default::default(),
                inner: plain.catalog(),
                store: plain.clone(),
                armed: Default::default(),
                rewrite: Default::default(),
                leaves: Default::default(),
                panics: Default::default(),
                compacts: Default::default(),
                holds: Default::default(),
                refuses: Default::default(),
                stalls: Default::default(),
                late: Default::default(),
                made: Default::default(),
                dropped: Default::default(),
                gone: Default::default(),
                absent: Default::default(),
                after: Default::default(),
                resends: Default::default(),
                waits: Default::default(),
                loses: Default::default(),
                before: Default::default(),
                fails: Default::default(),
                unheard: Default::default(),
            })
        };
        let held = |ns: &str| {
            let (reached, came) = tokio::sync::oneshot::channel();
            let (go, wait) = tokio::sync::oneshot::channel();
            let ns = NamespaceIdent::new(ns.into());
            let held = Held {
                ns,
                reached,
                go: wait,
            };
            (held, came, go)
        };
        // The delete's next rewrite of the episodes, its files swapped and the text not deleted again yet.
        let rewrite = |purges: &DemoteMidForget| {
            let (held, came, go) = held(&acme.namespace());
            *purges.made.lock().unwrap() = Some((memstore::EPISODES, held));
            (came, go)
        };
        let record = Episode::new("feed:1", b"xqtextless", &["*"]);
        let fact = Fact::new("deal:x", "says", "again").from_episodes(&[&record]);
        let facts = if with_fact { vec![fact] } else { vec![] };
        let one = std::slice::from_ref(&record);
        plain.commit(&acme, "test", one, &facts).await.unwrap();
        let named = [AclTarget::SourcePrefix("feed:".into())];
        let purges = wrapped();
        let deletes = Store::new(purges.clone());
        let (mut rewrites, mut on) = rewrite(&purges);
        let delete = tokio::spawn({
            let (operator, named) = (operator.clone(), named.clone());
            async move {
                memstore::offboard::forget_sources(
                    &deletes, &operator, "acme", None, &named, "feed:", false,
                )
                .await
            }
        });
        let mut sent = vec![];
        for n in 1..=sends {
            // One that answers first has seen nothing of the sends: the assertion at the end says what is left.
            let answered = async {
                while !delete.is_finished() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                biased;
                () = limit("the rewrite of the episodes", rewrites) => {}
                () = answered => break,
            }
            let server = wrapped();
            let (ledger, written, land) = held("memory_system");
            *server.late.lock().unwrap() = Some((memstore::LEDGER, 1, ledger));
            let (server, scope) = (Store::new(server), acme.clone());
            let (record, facts) = (record.clone(), facts.clone());
            let send =
                tokio::spawn(
                    async move { server.commit(&scope, "sender", &[record], &facts).await },
                );
            limit("the ledger", written).await;
            let go = on;
            (rewrites, on) = rewrite(&purges);
            match landed {
                true => {
                    land.send(()).unwrap();
                    send.await.unwrap().unwrap();
                }
                false => sent.push((land, send)),
            }
            if n == sends {
                purges.made.lock().unwrap().take();
            }
            go.send(()).unwrap();
        }
        let answer = tokio::time::timeout(Duration::from_secs(60), delete).await;
        let answer = answer.expect("the delete never ended").unwrap();
        for (land, send) in sent {
            land.send(()).unwrap();
            // Whether it is answered as saved or refused, nothing of it is there without its text.
            let _ = send.await.unwrap();
        }
        let left = async || {
            let fresh = Store::new(plain.catalog());
            let current = fresh.current_episodes(&acme).await.unwrap();
            let there = current.contains_key(&record.episode_id);
            (there, files_with(dir.path(), "xqtextless").len())
        };
        // One left by a pass in which it was sent again is counted, and the next run takes it.
        let left_for_later = match answer {
            Ok(_) => 0,
            Err(e) => match e.downcast_ref::<memstore::offboard::WrittenAgain>() {
                Some(again) => again.0,
                None => panic!("{what}: {e:#}"),
            },
        };
        if sends > 1 {
            let run = memstore::offboard::forget_sources(
                &plain, &operator, "acme", None, &named, "feed:", false,
            );
            run.await.unwrap();
        }
        seen.push((what, left_for_later, left().await));
        expected.push((
            seen.last().unwrap().0.clone(),
            usize::from(sends > 1),
            (false, 0),
        ));
    }
    // Per case: how many the answer counted, whether the record is current, the files with its text.
    assert_eq!(seen, expected);
}

/// `catalog`, that sends a record again at a point of a delete ([`Resend`]).
fn sends_again(catalog: &Arc<dyn Catalog>, store: &Store) -> Arc<DemoteMidForget> {
    Arc::new(DemoteMidForget {
        inner: catalog.clone(),
        store: store.clone(),
        armed: Default::default(),
        rewrite: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        dropped: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        resends: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        aside: Default::default(),
        made: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    })
}

/// A store on `catalog` and what holds its next commit once its rows are written, before its ledger row: told when it is
/// there, and it goes on once told to.
pub(crate) fn commits_late(catalog: &Arc<dyn Catalog>) -> (Store, impl Fn() -> Pause) {
    let late = sends_again(catalog, &Store::new(catalog.clone()));
    let store = Store::new(late.clone());
    let next = move || {
        let (reached, there) = tokio::sync::oneshot::channel();
        let (land, go) = tokio::sync::oneshot::channel();
        let ns = NamespaceIdent::new("memory_system".into());
        let held = Held { ns, reached, go };
        *late.late.lock().unwrap() = Some((memstore::LEDGER, 1, held));
        (there, land)
    };
    (store, next)
}

/// A record past its retention that is sent again while a purge or a night runs, at every point of it: with a time inside
/// the retention it is a new record, kept with its text and its fact, also where its text is put before the purge looks
/// at it and its row lands after. With its old time it stays hidden, is counted, and goes with the first purge after the
/// hour.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_past_its_retention_sent_again_while_a_purge_runs_is_kept_whole_or_goes() {
    let cases = [
        ("purge", true),
        ("purge", false),
        ("night", true),
        ("night", false),
    ];
    let runs = cases.map(|(how, new_time)| tokio::spawn(past_its_retention(how, new_time, false)));
    for run in runs {
        run.await.unwrap();
    }
}

/// So is one its author forgot and saves again while a purge erases its text.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_record_saved_again_while_its_text_is_erased_is_kept_whole() {
    if !crate::own_process(
        "offboarding::a_forgotten_record_saved_again_while_its_text_is_erased_is_kept_whole",
    ) {
        return;
    }
    // SAFETY: this test runs in a process of its own (`own_process`).
    unsafe { std::env::set_var("AMPUP_MEMORY_PURGE_FORGOTTEN", "on") };
    for how in ["purge", "night"] {
        Box::pin(past_its_retention(how, true, true)).await;
    }
}

async fn past_its_retention(how: &'static str, new_time: bool, forgotten: bool) {
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    std::fs::create_dir_all(&warehouse).unwrap();
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let base = dir.path().join("index").display().to_string();
    let plain = Store::new(catalog.clone()).with_index_base(base.clone());
    let acme = Scope::org("acme").unwrap();
    for scope in [&Scope::Org, &acme] {
        plain.ensure_scope(scope).await.unwrap();
    }
    let made = Event::new("test", "org.create", "acme");
    plain.append_directory(&[made]).await.unwrap();
    let rules = memstore::retention::Retention::parse(&["old:=30d".to_string()]).unwrap();
    plain.set_retention(&acme, "test", &rules).await.unwrap();
    let own = sends_again(&catalog, &plain);
    let quiet = &|_: &str| {};
    let left = || files_with(&warehouse, "xqagain");
    let bob = memstore::Principal::new("bob@acme.com", &[]);
    let points = [
        (memstore::QUOTES, 1),
        ("governance", 1),
        ("their commit", 1),
    ];
    let points = points
        .into_iter()
        .chain((1..).map(|n| (memstore::EPISODES, n)));
    for (before, nth) in points {
        let what = format!("{how}, new time {new_time}, sent again before {before} {nth}");
        let source = match forgotten {
            true => "mcp:remember_memory:test:aged",
            false => "old:aged",
        };
        let mut again = Episode::new(source, format!("xqagain {what}").as_bytes(), &["*"]);
        let mut old = again.clone();
        if !forgotten {
            old.occurred_at -= 60 * 86_400_000_000;
        }
        if !new_time {
            again = old.clone();
        }
        with_fact_and_span(&plain, &old, "xqagainfirst").await;
        if forgotten {
            let went = plain.forget(&acme, "test", &old.episode_id, |_| true).await;
            assert!(went.unwrap());
        }
        if before == "their commit" {
            // One that goes, so the episodes' rewrite has something to commit.
            let goes = Episode::new("goes", format!("xqagain goes {what}").as_bytes(), &["*"]);
            let target = AclTarget::Episode(goes.episode_id.clone());
            plain.commit(&acme, "test", &[goes], &[]).await.unwrap();
            plain
                .retract_episodes(&acme, "test", &target)
                .await
                .unwrap();
        }
        crate::put_long_ago(dir.path());
        *own.resends.lock().unwrap() = Some(Resend {
            record: again,
            before,
            nth,
            loads: 0,
            times: 1,
            rewritten: false,
            fact_alone: false,
            text_first: (before == "their commit").then(|| {
                let id = &old.episode_id;
                warehouse.join("memory_org_acme/episodes/bodies").join(id)
            }),
        });
        let store = Store::new(own.clone()).with_index_base(base.clone());
        let waits = match how {
            "purge" => {
                let done = store.purge_retracted_in(&acme.namespace()).await;
                done.unwrap().left_for_later
            }
            _ => {
                let mut plan = store.purge_plan(&acme, Duration::ZERO).await.unwrap();
                for table in memstore::offboard::ERASED_TABLES {
                    store
                        .rewrite_in(Some(&acme), table, false, plan.as_mut(), quiet)
                        .await
                        .unwrap();
                }
                let plan = plan.unwrap();
                // One its author forgot, whole again with every row of it, is counted as left.
                assert!(plan.left() <= usize::from(forgotten), "{what}");
                plan.counts.left_for_later
            }
        };
        let sent = own.resends.lock().unwrap().take().unwrap().times == 0;
        // Of what its author forgot, one saved again just then may wait: it was, or it wasn't yet.
        assert!(
            waits == usize::from(sent && !new_time) || (forgotten && sent && waits == 1),
            "{what}: {waits}"
        );
        let first = || files_with(&warehouse, "xqagainfirstfact");
        assert_eq!(first(), Vec::<PathBuf>::new(), "{what}");
        // The purge after the hour takes the old one and leaves the new.
        for later in [false, true] {
            if later {
                crate::put_long_ago(dir.path());
                plain.purge_retracted_in(&acme.namespace()).await.unwrap();
            }
            let fresh = Store::new(catalog.clone());
            let current = fresh.current_episodes(&acme).await.unwrap();
            let current =
                (current.get(&old.episode_id)).is_some_and(|e| e.acl != [memstore::FORGOTTEN]);
            assert_eq!(current, sent && new_time, "{what}, later {later}");
            if current {
                let text = fresh.episode_body(&acme, &bob, &old.episode_id).await;
                assert!(text.unwrap().is_some(), "{what}, later {later}: text");
                let fact = files_with(&warehouse, "xqagain0xfact");
                assert!(!fact.is_empty(), "{what}, later {later}: fact");
            }
        }
        if new_time {
            let target = AclTarget::Episode(old.episode_id.clone());
            plain
                .retract_episodes(&acme, "test", &target)
                .await
                .unwrap();
            plain.purge_retracted_in(&acme.namespace()).await.unwrap();
        }
        assert_eq!(left(), Vec::<PathBuf>::new(), "{what}, at the end");
        if !sent {
            assert!(nth > 3, "{what}: a purge loads the episodes {nth} times");
            break;
        }
    }
}

/// A record deleted for good and written again while its delete runs, before the last table is rewritten or between the
/// facts and the spans, leaves nothing in any file: for a delete by id, by source, a person forgotten and
/// the nightly window's purge. One written again for as long as a delete runs stops it at its last
/// pass: it answers that it isn't finished and how many records are left, says so in the audit, keeps the record's rows,
/// and the next one takes the rest. Of a person, none is written again.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_written_again_while_it_is_deleted_leaves_nothing() {
    if !crate::own_process("offboarding::a_record_written_again_while_it_is_deleted_leaves_nothing")
    {
        return;
    }
    written_again(Again::EachDelete).await;
}

/// So does one written again at any load of the episodes a purge makes once the facts are rewritten.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_written_again_at_any_load_of_a_purge_leaves_nothing() {
    if !crate::own_process(
        "offboarding::a_record_written_again_at_any_load_of_a_purge_leaves_nothing",
    ) {
        return;
    }
    written_again(Again::EveryLoadOfAPurge).await;
}

/// And at any load of them a night makes: the next one takes what it left.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_written_again_at_any_load_of_a_night_leaves_nothing() {
    if !crate::own_process(
        "offboarding::a_record_written_again_at_any_load_of_a_night_leaves_nothing",
    ) {
        return;
    }
    written_again(Again::EveryLoadOfANight).await;
}

/// A fact written again alone, and what a night leaves whose rewrite of a table before the episodes failed, go with the
/// next night. A released record written again is kept, and an export holds the facts of stored records alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_fact_written_again_alone_or_after_a_failed_night_leaves_nothing() {
    if !crate::own_process(
        "offboarding::a_fact_written_again_alone_or_after_a_failed_night_leaves_nothing",
    ) {
        return;
    }
    written_again(Again::Others).await;
}

/// The cases of [`written_again`], a test each: run on one store, its tables' history made every round slower than the
/// last.
#[derive(Clone, Copy)]
enum Again {
    EachDelete,
    EveryLoadOfAPurge,
    EveryLoadOfANight,
    Others,
}

/// `cases`, on a server and a store of their own: a record written again while it is deleted.
async fn written_again(cases: Again) {
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    std::fs::create_dir_all(&warehouse).unwrap();
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let base = dir.path().join("index").display().to_string();
    let plain = Store::new(catalog.clone()).with_index_base(base.clone());
    plain.ensure_scope(&Scope::Org).await.unwrap();
    let wrapped = || sends_again(&catalog, &plain);
    // The purges run here go through a catalog of their own: the server's reads in the background would send again too,
    // beside a purge and not in it.
    let (served, own) = (wrapped(), wrapped());
    let on = |how: &str| match how {
        "store" | "purge" | "night" => own.clone(),
        _ => served.clone(),
    };
    let url = servers(&plain, &issuer, vec![served.clone()])
        .await
        .remove(0);
    let s = url.as_str();
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    let acme = Scope::org("acme").unwrap();
    let rules = json!(["old:=30d"]);
    admin(s, json!({"op": "retention", "org": "acme", "rules": rules})).await;
    let quiet = &|_: &str| {};
    let left = || files_with(&warehouse, "xqagain");
    // One delete: None once it is finished, else how many records it says it leaves.
    let delete = async |how: &str, source: &str| -> Option<u64> {
        let store = Store::new(on(how)).with_index_base(base.clone());
        let op = match how {
            // Nothing of the server's after it.
            "store" => {
                store.purge_retracted_in(&acme.namespace()).await.unwrap();
                return None;
            }
            "night" => {
                let mut plan = store.purge_plan(&acme, Duration::ZERO).await.unwrap()?;
                for table in memstore::offboard::ERASED_TABLES {
                    store
                        .rewrite_in(Some(&acme), table, false, Some(&mut plan), quiet)
                        .await
                        .unwrap();
                }
                return (plan.left() > 0).then_some(plan.left() as u64);
            }
            "source" => json!({"op": "forget_source", "org": "acme", "sources": [source]}),
            "person" => {
                let user = source.split(':').nth(2).unwrap();
                json!({"op": "forget_user", "org": "acme", "user": user})
            }
            _ => json!({"op": "purge_retracted", "org": "acme"}),
        };
        let (status, body) = admin_as(s, ADMIN_KEY, op).await;
        let v: Value = serde_json::from_str(&body).unwrap();
        if status == 200 {
            assert!(v.get("finished").is_none(), "{how}: {body}");
            return None;
        }
        assert_eq!(
            (status, &v["finished"]),
            (409, &json!(false)),
            "{how}: {body}"
        );
        v["left_for_later"].as_u64()
    };
    let deletes: &[&str] = match cases {
        Again::EachDelete => &["id", "source", "person", "night"],
        _ => &[],
    };
    for &how in deletes {
        for (before, times) in [
            (memstore::QUOTES, 1),
            ("governance", 1),
            ("governance", usize::MAX),
        ] {
            let source = match how {
                "person" => format!("mcp:remember_memory:carol{before}{times}@acme.com:note"),
                _ => format!("mail:{how}{before}{times}"),
            };
            let what = format!("{how}, written again {times} times before {before}");
            let record = Episode::new(&source, format!("xqagain {what}").as_bytes(), &["*"]);
            with_fact_and_span(&plain, &record, "xqagainfirst").await;
            if ["id", "night"].contains(&how) {
                let target = AclTarget::Episode(record.episode_id.clone());
                plain
                    .retract_episodes(&acme, "test", &target)
                    .await
                    .unwrap();
            }
            assert!(!left().is_empty(), "{what}: nothing to delete");
            *on(how).resends.lock().unwrap() = Some(Resend {
                record: record.clone(),
                before,
                nth: 1,
                loads: 0,
                times,
                rewritten: false,
                fact_alone: false,
                text_first: None,
            });
            let answer = delete(how, &source).await;
            let sent = on(how).resends.lock().unwrap().take().unwrap();
            assert!(sent.times < times, "{what}: never written again");
            // The night makes one pass, and the next one takes the rest.
            if how == "person" {
                // Each refused.
                assert_eq!(answer, None, "{what}");
            } else if times == usize::MAX || how == "night" {
                assert_eq!(answer, Some(1), "{what}");
                let audit = admin(s, json!({"op": "audit", "org": "acme"}))
                    .await
                    .to_string();
                assert!(
                    how == "night" || audit.contains("unfinished (1 record(s) were written again"),
                    "{what}: {audit}"
                );
                assert_eq!(delete(how, &source).await, None, "{what}, the next");
            } else {
                assert_eq!(answer, None, "{what}");
            }
            assert_eq!(left(), Vec::<PathBuf>::new(), "{what}");
        }
    }

    // At every load of the episodes once the facts are rewritten: their own rewrite, and what follows it. The
    // night's next one takes what the first left.
    let loads: &[&str] = match cases {
        Again::EveryLoadOfAPurge => &["store"],
        Again::EveryLoadOfANight => &["night"],
        _ => &[],
    };
    for &how in loads {
        for nth in 1.. {
            let what = format!("{how}, written again at load {nth} of the episodes");
            let record = Episode::new(
                &format!("mail:{how}{nth}"),
                format!("xqagain {what}").as_bytes(),
                &["*"],
            );
            with_fact_and_span(&plain, &record, "xqagainfirst").await;
            let target = AclTarget::Episode(record.episode_id.clone());
            plain
                .retract_episodes(&acme, "test", &target)
                .await
                .unwrap();
            *on(how).resends.lock().unwrap() = Some(Resend {
                record: record.clone(),
                before: memstore::EPISODES,
                nth,
                loads: 0,
                times: 1,
                rewritten: false,
                fact_alone: false,
                text_first: None,
            });
            let answer = delete(how, "").await;
            assert!(answer.is_none() || how == "night", "{what}");
            let sent = on(how).resends.lock().unwrap().take().unwrap();
            if how == "night" {
                assert_eq!(delete(how, "").await, None, "{what}, the next");
            }
            assert_eq!(left(), Vec::<PathBuf>::new(), "{what}");
            if sent.times == 1 {
                assert!(nth > 3, "a purge loads the episodes {nth} times");
                break;
            }
        }
    }
    if !matches!(cases, Again::Others) {
        return;
    }

    // A fact alone, written once the night has passed the facts: it leaves the record too, by which the next finds it.
    let record = Episode::new("mail:factalone", b"xqagain fact alone", &["*"]);
    with_fact_and_span(&plain, &record, "xqagainfirst").await;
    let target = AclTarget::Episode(record.episode_id.clone());
    plain
        .retract_episodes(&acme, "test", &target)
        .await
        .unwrap();
    *own.resends.lock().unwrap() = Some(Resend {
        record,
        before: "governance",
        nth: 1,
        loads: 0,
        times: 1,
        rewritten: false,
        fact_alone: true,
        text_first: None,
    });
    assert_eq!(delete("night", "").await, Some(1), "a fact alone");
    assert_eq!(own.resends.lock().unwrap().take().unwrap().times, 0);
    assert_eq!(delete("night", "").await, None, "a fact alone, the next");
    assert_eq!(left(), Vec::<PathBuf>::new(), "a fact alone");

    // One a delete held nothing back of is current again once it is written again: a purge keeps what was written.
    for how in ["id", "night"] {
        let source = format!("import:{how}");
        let record = Episode::new(&source, format!("xqreleased {how}").as_bytes(), &["*"]);
        with_fact_and_span(&plain, &record, "xqagainfirst").await;
        let target = AclTarget::SourcePrefix(source.clone());
        plain.release_all(&acme, "test", &[target]).await.unwrap();
        crate::put_long_ago(dir.path());
        *on(how).resends.lock().unwrap() = Some(Resend {
            record: record.clone(),
            before: "governance",
            nth: 1,
            loads: 0,
            times: 1,
            rewritten: false,
            fact_alone: false,
            text_first: None,
        });
        assert_eq!(delete(how, "").await, None, "{how}, released");
        assert_eq!(on(how).resends.lock().unwrap().take().unwrap().times, 0);
        assert!(files_with(&warehouse, "xqagainfirstfact").is_empty());
        for of in [
            "xqagain0xfact",
            "xqagain0xspan",
            &format!("xqreleased {how}"),
        ] {
            assert!(!files_with(&warehouse, of).is_empty(), "{how}: {of} went");
        }
        let op = json!({"op": "forget_source", "org": "acme", "sources": [source]});
        admin(s, op).await;
        assert_eq!(left(), Vec::<PathBuf>::new(), "{how}, released");
    }

    // A night whose rewrite of the facts fails leaves the episodes, by which the next finds the facts.
    let record = Episode::new("mail:failed", b"xqagain failed", &["*"]);
    with_fact_and_span(&plain, &record, "xqagainfirst").await;
    let target = AclTarget::Episode(record.episode_id.clone());
    plain
        .retract_episodes(&acme, "test", &target)
        .await
        .unwrap();
    let mut plan = plain.purge_plan(&acme, Duration::ZERO).await.unwrap();
    // SAFETY: this test runs in a process of its own (`own_process`).
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "stop_before_rewrite=facts") };
    for table in memstore::offboard::ERASED_TABLES {
        let done = plain
            .rewrite_in(Some(&acme), table, false, plan.as_mut(), quiet)
            .await;
        let stops = [memstore::FACTS, memstore::EPISODES].contains(&table);
        assert_eq!(done.is_err(), stops, "{table}");
    }
    unsafe { std::env::remove_var("AMPUP_MEMORY_TEST") };
    assert_eq!(delete("night", "").await, None);
    assert_eq!(left(), Vec::<PathBuf>::new(), "after a night that failed");

    // The operator's export holds the facts of stored records alone, and those that cite none.
    let gone = Episode::new("mail:unstored", b"never stored", &["*"]);
    let says = |tag: &str| Fact::new("deal:export", "says", tag);
    let facts = [
        says("xqcitesgone").from_episodes(&[&gone]),
        says("xqcitesnone"),
    ];
    plain.commit(&acme, "test", &[], &facts).await.unwrap();
    let export = admin(s, json!({"op": "export_org", "org": "acme"}))
        .await
        .to_string();
    assert!(export.contains("xqcitesnone"), "{export}");
    assert!(!export.contains("xqcitesgone"), "{export}");
}

/// A purge that ends two rewrites which stopped, the facts' with its commit still on its way, and is stopped itself
/// before it deleted the episodes' copy of the purged text: the next one finishes, no file holds that text, and every
/// other fact is read as before once the late commit arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_purge_that_ends_a_stopped_rewrite_keeps_every_other_fact() {
    use iceberg::transaction::{ApplyTransactionAction, Transaction};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let plain = Store::new(catalog.clone());
    let served = Arc::new(DemoteMidForget {
        aside: Default::default(),
        inner: catalog.clone(),
        store: plain.clone(),
        armed: Default::default(),
        rewrite: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        made: Default::default(),
        dropped: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        resends: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    });
    let acme = Scope::org("acme").unwrap();
    for tag in ["xqstays", "xqstaystoo"] {
        seed(&plain, &acme, tag).await;
    }
    // No fact cites it, so the purge has nothing of its own to rewrite in the facts.
    let source = "slack:gone:1";
    let mut gone = Episode::new(source, b"xqpurgednote", &["*"]);
    // In its row too, which a rewrite of the episodes copies.
    gone.about = vec!["person:xqpurgednote".into()];
    plain.commit(&acme, "test", &[gone], &[]).await.unwrap();

    // A rewrite of `table`, held at its commit (its third update: after its name, and that refreshed) and not
    // refreshed for two hours: itself, what lets it go on, and its folder.
    let stopped = async |table: &'static str| {
        let ident = TableIdent::new(NamespaceIdent::new(acme.namespace()), table.into());
        let (reached, waits) = tokio::sync::oneshot::channel();
        let (go, held) = tokio::sync::oneshot::channel();
        let ns = ident.namespace().clone();
        let hold = Held {
            ns,
            reached,
            go: held,
        };
        *served.late.lock().unwrap() = Some((table, 3, hold));
        let (store, scope) = (Store::new(served.clone()), acme.clone());
        let run = tokio::spawn(async move {
            let quiet = &memstore::offboard::quiet;
            store
                .rewrite_in(Some(&scope), table, true, None, quiet)
                .await
        });
        waits.await.unwrap();
        let t = catalog.load_table(&ident).await.unwrap();
        let prefix = "memstore.rewrite-pending.";
        let props = t.metadata().properties();
        let name = props.keys().find(|k| k.starts_with(prefix)).unwrap();
        let old = (chrono::Utc::now().timestamp_millis() - 2 * 3_600_000).to_string();
        let tx = Transaction::new(&t);
        tx.update_table_properties()
            .set(name.clone(), old)
            .apply(tx)
            .unwrap()
            .commit(&*catalog)
            .await
            .unwrap();
        let at = t.metadata().location().trim_start_matches("file://");
        let folder = format!("{at}/data/rewrite-{}", &name[prefix.len()..]);
        (run, go, PathBuf::from(folder))
    };
    let (dead, _never, copy) = stopped(memstore::EPISODES).await;
    dead.abort();
    let (late, go, facts) = stopped(memstore::FACTS).await;
    let purged_in = |at: &Path| files_with(at, "xqpurgednote");
    assert!(!purged_in(&copy).is_empty(), "the rewrite copied the note");

    plain
        .retract_episodes(&acme, "test", &AclTarget::Source(source.into()))
        .await
        .unwrap();
    let deletable = |mode| {
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    deletable(0o555);
    let cut = plain.purge_retracted_in(&acme.namespace()).await;
    deletable(0o755);
    assert!(cut.is_err(), "{cut:?}");
    let purged = plain.purge_retracted_in(&acme.namespace()).await.unwrap();
    assert_eq!(purged.episodes, 1);
    let left = purged_in(dir.path());
    assert!(left.is_empty(), "{left:?}");
    assert!(!facts.exists(), "files of the facts' ended rewrite");

    go.send(()).unwrap();
    let late = late.await.unwrap();
    // Refused, and not tried again: it finds that it was ended.
    let why = format!("{:#}", late.expect_err("the late rewrite landed"));
    assert!(why.contains("taken for one that died"), "{why}");
    let who = memstore::Principal::new("alice@acme.com", &[]);
    let mut read: Vec<String> = Store::new(catalog)
        .read(&acme, &who, None)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.value)
        .collect();
    read.sort();
    assert_eq!(read, ["xqstays", "xqstaystoo"]);
}

/// A purge of a team ends only once nothing of the team's is left in storage, wherever it stopped before:
/// - its files can't all be deleted, a table can't be dropped, or a dropped table's last files can't be deleted: the
///   purge isn't done, and the next run, a person's or the night's, leaves no file of the team's;
/// - a file in the team's folder that is no listed table's goes too;
/// - nothing in the folder is deleted by a purge that lost its lease, or whose team was made since;
/// - a table at a location that holds another team's, or the ledger's, is refused, and nothing there is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_team_purge_ends_only_once_its_folder_is_empty() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    std::fs::create_dir_all(&warehouse).unwrap();
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let served = Arc::new(DemoteMidForget {
        aside: Default::default(),
        inner: catalog.clone(),
        store: store.clone(),
        armed: Default::default(),
        rewrite: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        made: Default::default(),
        resends: Default::default(),
        dropped: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    });
    let urls = servers(&store, &issuer, vec![served.clone(), catalog.clone()]).await;
    let (a, b) = (urls[0].as_str(), urls[1].as_str());
    let org = json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"});
    admin(b, org).await;
    let alice = id_token(&issuer, "alice@acme.com");
    let ns = |t: &str| NamespaceIdent::new(Scope::team("acme", t).unwrap().namespace());
    let folder = |t: &str| warehouse.join(Scope::team("acme", t).unwrap().namespace());
    let stored = |t: &str| {
        let (mut files, mut dirs) = (vec![], vec![folder(t)]);
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).into_iter().flatten() {
                let p = e.unwrap().path();
                if p.is_dir() { &mut dirs } else { &mut files }.push(p);
            }
        }
        files
    };
    let hold = |t: &str| {
        let (reached, about_to) = tokio::sync::oneshot::channel();
        let (go, held) = tokio::sync::oneshot::channel();
        let ns = ns(t);
        let held = Held {
            ns,
            reached,
            go: held,
        };
        (held, about_to, go)
    };
    let ask = |req: Value| {
        let a = a.to_string();
        tokio::spawn(async move { admin_as(&a, ADMIN_KEY, req).await })
    };
    let team = async |t: &str| {
        admin(b, json!({"op": "create_team", "org": "acme", "team": t})).await;
        let c = json!({"op": "add_to_team", "org": "acme", "team": t, "users": ["alice@acme.com"]});
        admin(b, c).await;
        let note = format!("xqnote{t} the note");
        remember(b, &format!("?org=acme&team={t}"), &alice, &note).await;
    };
    let purge = |t: &str| json!({"op": "purge_team", "org": "acme", "team": t, "confirm": t});
    let finish =
        |t: &str| json!({"op": "finish_team_purge", "org": "acme", "team": t, "confirm": t});
    let open = async |t: &str| {
        let mut dry = finish(t);
        dry["dry_run"] = json!(true);
        admin(b, dry).await["purging"] == true
    };
    let mode = |dir: PathBuf, mode: u32| {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    // Another team whose name begins with this one's.
    team("m1").await;

    // A file that can't be deleted: its table stays in the catalog.
    team("m").await;
    let episodes = folder("m").join("episodes/metadata");
    mode(episodes.clone(), 0o555);
    let (status, said) = admin_as(a, ADMIN_KEY, purge("m")).await;
    mode(episodes, 0o755);
    assert_ne!(status, 200, "{said}");
    let table = TableIdent::new(ns("m"), "episodes".into());
    assert!(
        catalog.table_exists(&table).await.unwrap(),
        "a table was dropped with its files still there"
    );
    assert!(open("m").await);
    admin(a, finish("m")).await;
    assert_eq!(stored("m"), Vec::<PathBuf>::new());

    // A table that can't be dropped.
    team("n").await;
    *served.refuses.lock().unwrap() = Some(ns("n"));
    assert_ne!(admin_as(a, ADMIN_KEY, purge("n")).await.0, 200);
    assert!(open("n").await);
    admin(a, finish("n")).await;
    assert_eq!(stored("n"), Vec::<PathBuf>::new());

    // A dropped table's last files: no catalog lists it any more, and the night finds them.
    team("o").await;
    let tables = std::fs::read_dir(folder("o")).unwrap();
    let dirs: Vec<PathBuf> = tables.map(|t| t.unwrap().path().join("metadata")).collect();
    let lock = dirs.clone();
    *served.after.lock().unwrap() = Some((
        ns("o"),
        Box::new(move || lock.into_iter().for_each(|d| mode(d, 0o555))),
    ));
    let (status, said) = admin_as(a, ADMIN_KEY, purge("o")).await;
    dirs.into_iter().for_each(|d| mode(d, 0o755));
    assert_ne!(status, 200, "{said}");
    assert!(open("o").await && !stored("o").is_empty());
    let until = chrono::Utc::now() + Duration::from_secs(600);
    let r = memstore::team_purge::retry(&store, false, until)
        .await
        .unwrap();
    assert_eq!(r.finished, [Scope::team("acme", "o").unwrap()], "{r:?}");
    assert_eq!(stored("o"), Vec::<PathBuf>::new());

    // A file under no table, with no purge open.
    let no_table = |t: &str| {
        let dir = folder(t).join("other/metadata");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("m0.avro"), "a file under no table").unwrap();
    };
    no_table("o");
    assert!(!open("o").await);
    admin(a, purge("o")).await;
    assert_eq!(stored("o"), Vec::<PathBuf>::new());

    // Stalled about to empty the folder, past its lease; another request makes the team meanwhile.
    team("p").await;
    no_table("p");
    let (held, about_to, go) = hold("p");
    *served.absent.lock().unwrap() = Some(held);
    let first = ask(purge("p"));
    about_to.await.unwrap();
    let key = format!("purge:{}", Scope::team("acme", "p").unwrap());
    let task = auth::hex(&sha2::Sha256::digest(key.as_bytes()));
    let lease = warehouse.join(format!("memory_system/_task-{task}"));
    let epochs = std::fs::read_dir(&lease).unwrap().filter_map(|f| {
        let name = f.unwrap().file_name().into_string().unwrap();
        name.strip_prefix("epoch-")?.parse::<u64>().ok()
    });
    let next = epochs.max().unwrap() + 1;
    let another = json!({"holder": "another", "at": 0, "released": true}).to_string();
    for f in ["beat", "epoch"] {
        std::fs::write(lease.join(format!("{f}-{next:020}")), &another).unwrap();
    }
    // Until the first has seen it.
    tokio::time::sleep(memstore::writer::BEAT + Duration::from_secs(3)).await;
    team("p").await;
    // It may have stopped by itself.
    let _ = go.send(());
    let (status, said) = first.await.unwrap();
    assert!(
        !files_with(&folder("p"), "xqnotep").is_empty(),
        "a purge without its lease emptied the new team's folder"
    );
    assert_ne!(status, 200, "{said}");

    // A team that is there once the tables are gone, as a server from before claims makes one.
    team("s").await;
    let (held, about_to, go) = hold("s");
    *served.gone.lock().unwrap() = Some(held);
    let first = ask(purge("s"));
    about_to.await.unwrap();
    let mut made = Event::new("svc:platform", "team.create", "acme");
    made.team = Some("s".into());
    store.append_directory(&[made]).await.unwrap();
    let s = Scope::team("acme", "s").unwrap();
    let lagging = Store::new(catalog.clone());
    lagging.ensure_scope(&s).await.unwrap();
    let note = Episode::new("notes", b"xqmades the note", &["*"]);
    lagging.commit(&s, "test", &[note], &[]).await.unwrap();
    go.send(()).unwrap();
    let (status, said) = first.await.unwrap();
    assert!(
        !files_with(&folder("s"), "xqmades").is_empty(),
        "a purge without its claim emptied the new team's folder"
    );
    assert_ne!(status, 200, "{said}");

    // Tables at locations that aren't theirs alone, all in this test's warehouse: the folder the ledger is in, the
    // ledger's own, one that reaches a file of m1's by `..`, and one with m1's note in it.
    let ledger = warehouse.join("memory_system/ledger");
    let schema = catalog
        .load_table(&TableIdent::new(ns("m1"), "episodes".into()))
        .await
        .unwrap()
        .metadata()
        .current_schema()
        .as_ref()
        .clone();
    let kept = folder("m1").join("kept");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("file"), "a file of m1's").unwrap();
    let relative = folder("v")
        .join("..")
        .join(kept.strip_prefix(&warehouse).unwrap());
    for (t, at) in [
        ("u", warehouse.join("memory_system")),
        ("r", ledger.clone()),
        ("v", relative),
        ("q", folder("m1")),
    ] {
        team(t).await;
        let odd = TableCreation::builder()
            .name("odd".into())
            .schema(schema.clone())
            .location(format!("file://{}", at.display()))
            .build();
        catalog.create_table(&ns(t), odd).await.unwrap();
        let (status, said) = admin_as(a, ADMIN_KEY, purge(t)).await;
        assert!(
            !files_with(&folder("m1"), "xqnotem1").is_empty(),
            "a purge of {t} deleted another team's note"
        );
        assert!(
            kept.join("file").exists(),
            "a purge of {t} deleted another team's file"
        );
        assert!(
            ledger.join("data").exists(),
            "a purge of {t} deleted the ledger's files"
        );
        assert_ne!(status, 200, "{said}");
    }
}

/// A local store's file is written under another name first ([`memstore::platform`]). Killed before it takes its own, or
/// left there while the store is open, its text goes with a forget of the record, and with the store's next start.
#[tokio::test(flavor = "multi_thread")]
async fn a_local_file_left_half_replaced_goes_with_a_forget() {
    const NAME: &str = "offboarding::a_local_file_left_half_replaced_goes_with_a_forget";
    const SAVES: &str = "AMPUP_MEMORY_TEST_SAVES_IN";
    let acme = Scope::org("acme").unwrap();
    let record = Episode::new("note:xqhalf", b"xqhalf text", &["*"]);
    // The process that is killed: it saves the record.
    if let Some(dir) = std::env::var_os(SAVES) {
        let hold = Path::new(&dir).join("hold");
        // SAFETY: a process of its own, before any store.
        unsafe {
            std::env::set_var(
                "AMPUP_MEMORY_TEST",
                format!("pause_before_rename={}", hold.display()),
            );
        }
        let store = crate::local_store(Path::new(&dir)).await;
        for scope in [&Scope::Org, &acme] {
            store.ensure_scope(scope).await.unwrap();
        }
        std::fs::write(Path::new(&dir).join("ready"), "").unwrap();
        while !Path::new(&dir).join("go").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let one = std::slice::from_ref(&record);
        store.commit(&acme, "test", one, &[]).await.unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let writing = dir.path().join("warehouse/.writing");
    let held = || files_with(&writing, "xqhalf text");
    let hold = dir.path().join("hold");
    let mut saves = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([NAME, "--exact", "--nocapture"])
        .env(SAVES, dir.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let began = Instant::now();
    let mut wait = async |what: &str, done: &dyn Fn() -> bool| {
        while !done() {
            let ended = saves.try_wait().unwrap();
            assert!(
                ended.is_none() && began.elapsed() < Duration::from_secs(60),
                "never {what}; it ended: {ended:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    wait("ready", &|| dir.path().join("ready").exists()).await;
    std::fs::write(&hold, "").unwrap();
    std::fs::write(dir.path().join("go"), "").unwrap();
    wait("wrote the text", &|| !held().is_empty()).await;
    saves.kill().await.unwrap();
    assert!(!held().is_empty(), "killed before its rename");

    let store = crate::local_store(dir.path()).await;
    let text = || files_with(dir.path(), "xqhalf text");
    assert_eq!(text(), Vec::<PathBuf>::new(), "after a start");
    let one = std::slice::from_ref(&record);
    store.commit(&acme, "test", one, &[]).await.unwrap();
    std::fs::create_dir_all(&writing).unwrap();
    std::fs::write(writing.join("left"), "xqhalf text").unwrap();
    let target = AclTarget::Episode(record.episode_id.clone());
    store
        .retract_episodes(&acme, "test", &target)
        .await
        .unwrap();
    store.purge_retracted_in(&acme.namespace()).await.unwrap();
    assert_eq!(text(), Vec::<PathBuf>::new(), "after a forget");
}

/// A save held up as its commit is sent, for longer than any grace, while another store trims the same table and
/// sweeps what no snapshot names: the table is read whole afterwards, with the save's row in it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_save_held_while_a_local_table_is_swept_leaves_it_readable() {
    let acme = Scope::org("acme").unwrap();
    // A note and a fact of it, each under a source of its own.
    let save = async |store: &Store, scope: &Scope, tag: &str| {
        let note = Episode::new(&format!("note:{tag}"), tag.as_bytes(), &["*"]);
        let fact = Fact::new(&format!("deal:{tag}"), "owner", tag).from_episodes(&[&note]);
        store.commit(scope, "test", &[note], &[fact]).await.unwrap();
    };
    for table in [memstore::EPISODES, memstore::FACTS] {
        let dir = tempfile::tempdir().unwrap();
        let catalog = platform::local_dir(dir.path()).await.unwrap();
        let plain = Store::new(catalog.clone());
        let served = Arc::new(DemoteMidForget {
            aside: Default::default(),
            inner: catalog.clone(),
            store: plain.clone(),
            armed: Default::default(),
            rewrite: Default::default(),
            leaves: Default::default(),
            panics: Default::default(),
            compacts: Default::default(),
            holds: Default::default(),
            refuses: Default::default(),
            stalls: Default::default(),
            late: Default::default(),
            made: Default::default(),
            dropped: Default::default(),
            gone: Default::default(),
            absent: Default::default(),
            after: Default::default(),
            resends: Default::default(),
            waits: Default::default(),
            loses: Default::default(),
            before: Default::default(),
            fails: Default::default(),
            unheard: Default::default(),
        });
        plain.ensure_scope(&acme).await.unwrap();
        for tag in ["one", "two"] {
            save(&plain, &acme, tag).await;
        }

        let ident = TableIdent::new(NamespaceIdent::new(acme.namespace()), table.into());
        let (reached, held) = tokio::sync::oneshot::channel();
        let (go, told) = tokio::sync::oneshot::channel();
        let ns = ident.namespace().clone();
        let hold = Held {
            ns,
            reached,
            go: told,
        };
        *served.late.lock().unwrap() = Some((table, 1, hold));
        let (store, scope) = (Store::new(served.clone()), acme.clone());
        let late = tokio::spawn(async move { save(&store, &scope, "late").await });
        held.await.unwrap();

        // The manifest lists in the table's folder, and which of them its snapshots name.
        let lists = async || {
            let t = catalog.load_table(&ident).await.unwrap();
            let at = t.metadata().location().trim_start_matches("file://");
            let there: HashSet<PathBuf> = std::fs::read_dir(format!("{at}/metadata"))
                .unwrap()
                .map(|f| f.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("snap-")
                })
                .collect();
            let named: HashSet<PathBuf> = (t.metadata().snapshots())
                .map(|s| PathBuf::from(s.manifest_list().trim_start_matches("file://")))
                .collect();
            (there, named)
        };
        let (there, named) = lists().await;
        let its: Vec<PathBuf> = there.difference(&named).cloned().collect();
        assert_eq!(its.len(), 1, "the held save's list");
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(8 * 86400);
        for p in &there {
            let f = std::fs::File::options().write(true).open(p).unwrap();
            f.set_modified(long_ago).unwrap();
        }
        let other = Store::new(catalog.clone());
        other.trim_listed(Some(&acme), &[table], 10).await.unwrap();
        assert!(!its[0].exists(), "{table}: nothing was swept");
        go.send(()).unwrap();
        late.await.unwrap();

        let (there, named) = lists().await;
        let missing: Vec<_> = named.difference(&there).collect();
        assert!(
            missing.is_empty(),
            "{table} names what was swept: {missing:?}"
        );
        let after = Store::new(catalog.clone());
        let notes = after.current_episodes(&acme).await.unwrap();
        assert_eq!(notes.len(), 3, "{table}");
        let me = memstore::Principal::new("alice@acme.com", &[]);
        let facts = after.read(&acme, &me, None).await.unwrap();
        assert_eq!(facts.len(), 3, "{table}");
    }
}

/// A save fails while another of its appends has written its files and waits for the catalog: that append still ends, as
/// saved or cleaned up. Sent again, saved and then deleted for good, the record's text is in no file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_saves_other_append_leaves_no_text_behind() {
    let acme = Scope::org("acme").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let served = Arc::new(DemoteMidForget {
        inner: catalog.clone(),
        store: Store::new(catalog.clone()),
        aside: Default::default(),
        rewrite: Default::default(),
        armed: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        made: Default::default(),
        dropped: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        resends: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    });
    let store = Store::new(served.clone());
    store.ensure_scope(&acme).await.unwrap();
    let first = Episode::new("note:first", b"first", &["*"]);
    let fact = Fact::new("deal:first", "owner", "first").from_episodes(&[&first]);
    store
        .commit(&acme, "test", &[first], &[fact])
        .await
        .unwrap();

    let record = Episode::new("note:xqends", b"xqends text", &["*"]);
    let fact = Fact::new("deal:one", "owner", "xqends value").from_episodes(&[&record]);
    let save = || {
        let (store, acme, record, fact) =
            (store.clone(), acme.clone(), record.clone(), fact.clone());
        tokio::spawn(async move { store.commit(&acme, "test", &[record], &[fact]).await })
    };
    let ns = NamespaceIdent::new(acme.namespace());
    let (reached, facts_wait) = tokio::sync::oneshot::channel();
    let (go, told) = tokio::sync::oneshot::channel();
    let hold = Held {
        ns: ns.clone(),
        reached,
        go: told,
    };
    *served.late.lock().unwrap() = Some((memstore::FACTS, 1, hold));
    let (said, episodes_wait) = tokio::sync::oneshot::channel();
    let (fail, told) = tokio::sync::oneshot::channel();
    *served.waits.lock().unwrap() = Some((memstore::EPISODES, said, told));
    let failed = save();
    facts_wait.await.unwrap();
    episodes_wait.await.unwrap();
    let text = || files_with(dir.path(), "xqends value");
    assert!(!text().is_empty(), "the facts' files aren't written yet");
    *served.fails.lock().unwrap() = Some(TableIdent::new(ns, memstore::EPISODES.into()));
    fail.send(()).unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let _ = go.send(());
    let heard = failed.await.unwrap();
    assert!(heard.is_err(), "saved, though its episode wasn't");
    *served.fails.lock().unwrap() = None;

    save().await.unwrap().unwrap();
    let target = AclTarget::Episode(record.episode_id.clone());
    store
        .retract_episodes(&acme, "test", &target)
        .await
        .unwrap();
    store.purge_retracted_in(&acme.namespace()).await.unwrap();
    assert_eq!(text(), Vec::<PathBuf>::new(), "its fact");
    let left = files_with(dir.path(), "xqends text");
    assert_eq!(left, Vec::<PathBuf>::new(), "its text");
}

/// A server stops while it takes a save refused for a forgotten person out of storage, before either table's rows went:
/// the same person's forget, run again, leaves neither the text nor a fact of it in any file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forget_run_again_finishes_what_a_stopped_server_was_taking_back() {
    use memstore::forgets::Begun;
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let op = memstore::people::directory::Actor {
        user: "op".into(),
        superuser: true,
        ..Default::default()
    };
    for (org, stops_at) in [("one", memstore::FACTS), ("two", memstore::EPISODES)] {
        let made = json!({"op": "create_org", "org": org, "admin": "alice@acme.com"});
        memstore::people::directory::apply(&store, &op, &serde_json::from_value(made).unwrap())
            .await
            .unwrap();
        let scope = Scope::org(org).unwrap();
        store.ensure_scope(&scope).await.unwrap();
        let forget = || memstore::offboard::forget_user(&store, &op, "bea@acme.com", Some(org));

        let stops = DemoteMidForget::on(store.catalog());
        let server = Store::new(stops.clone());
        let began = server.directory_loaded_after(None).await.unwrap().last_at;
        forget().await.unwrap();
        // The save's own append is the table's first update, the taking back its next.
        let updates = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        stops.before(&scope.namespace(), stops_at, usize::MAX, move || {
            let nth = updates.fetch_add(1, Ordering::SeqCst);
            async move { assert!(nth == 0, "the server stops here") }
        });
        let (text, value) = (format!("xqtext{org}"), format!("xqvalue{org}"));
        let source = "mcp:remember_memory:bea@acme.com:notes";
        let note = Episode::new(source, text.as_bytes(), &["*"]);
        let fact = Fact::new("deal:one", "owner", &value).from_episodes(&[&note]);
        let (notes, facts) = ([note], [fact]);
        let save = server.commit(&scope, "bea@acme.com", &notes, &facts);
        let heard = memstore::log_org::since(Some(Begun::At(began)), save).await;
        assert!(heard.is_err(), "{org}: saved after their forget");
        *stops.before.lock().unwrap() = None;
        let left = |word: &str| files_with(dir.path(), word);
        let midway = !left(&value).is_empty() || !left(source).is_empty();
        assert!(midway, "{org}: it did not stop midway");

        forget().await.unwrap();
        assert_eq!(left(&value), Vec::<PathBuf>::new(), "{org}: the fact");
        assert_eq!(left(&text), Vec::<PathBuf>::new(), "{org}: the text");
    }
}

/// A record deleted without holding it back and written again while a purge takes it is a new one: its new rows and
/// what cites them stay, with its body, however far the purge has come and also where they say what the old ones said.
/// The rows from before go. Of a record deleted for good beside it everything goes, what was written or logged meanwhile
/// too.
#[tokio::test(flavor = "multi_thread")]
async fn a_purge_keeps_a_released_record_written_again_and_nothing_of_a_deleted_one() {
    let tables = memstore::offboard::ERASED_TABLES;
    for sent_before in [tables[0], memstore::QUOTES, memstore::EPISODES] {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::local_store(dir.path()).await;
        let acme = Scope::org("acme").unwrap();
        for scope in [&Scope::Org, &acme] {
            store.ensure_scope(scope).await.unwrap();
        }
        let (again, held) = (
            Episode::new("note:again", b"xqagainbody", &["*"]),
            Episode::new("mail:held", b"xqheldbody", &["*"]),
        );
        let write = async |e: &Episode, tag: &str, when: &str| {
            let facts = [format!("{tag}{when}fact"), format!("{tag}samefact")]
                .map(|v| Fact::new("deal:x", "says", &v).from_episodes(&[e]));
            let one = std::slice::from_ref(e);
            store.commit(&acme, "test", one, &facts).await.unwrap();
            let span = memstore::otel_spans::SpanRow {
                trace_id: "ab".repeat(16).into(),
                span_id: format!("{tag}{when}span").into(),
                episode: e.episode_id.clone().into(),
                span: "{}".into(),
                ..Default::default()
            };
            store.write_otel_spans(&acme, &[span]).await.unwrap();
        };
        let log = async |e: &Episode, question: String| {
            let table = store
                .write_target(&acme.namespace(), memstore::QA_LOG)
                .await;
            let text = |v: &str| {
                Arc::new(arrow_array::StringArray::from(vec![v.to_string()]))
                    as arrow_array::ArrayRef
            };
            let now = || memstore::ts([Some(memstore::now_micros())]);
            let columns = vec![
                ("commit_id", text(&uuid::Uuid::new_v4().to_string())),
                ("answer_id", text(&question)),
                ("asker", text("bob@acme.com")),
                ("question", text(&question)),
                ("cited", text("")),
                ("episodes", text(&e.episode_id)),
                ("asked_at", now()),
                ("recorded_at", now()),
            ];
            let recommit = memstore::OnConflict::Recommit;
            memstore::appended(&*store.catalog(), &table.unwrap(), columns, recommit)
                .await
                .unwrap();
        };
        for (e, tag) in [(&again, "xqagain"), (&held, "xqheld")] {
            write(e, tag, "old").await;
            log(e, format!("{tag}oldanswer")).await;
        }
        let released = store.retract_released(&acme, "test", "note:").await;
        assert_eq!(released.unwrap().len(), 1);
        let target = AclTarget::Episode(held.episode_id.clone());
        store
            .retract_episodes(&acme, "test", &target)
            .await
            .unwrap();
        crate::put_long_ago(dir.path());
        let mut plan = store.purge_plan(&acme, Duration::ZERO).await.unwrap();
        assert_eq!(plan.as_ref().map(|p| p.episodes()), Some(2));
        let mut erase = async |table: &str| {
            let quiet = &|_: &str| {};
            store
                .rewrite_in(Some(&acme), table, false, plan.as_mut(), quiet)
                .await
                .unwrap();
        };
        for table in tables {
            if table == sent_before {
                write(&again, "xqagain", "new").await;
                write(&held, "xqheld", "new").await;
                if table == memstore::QUOTES {
                    // However long the purge takes from here, the new row says its text stays.
                    crate::put_long_ago(dir.path());
                }
            }
            if table == memstore::QA_LOG {
                // This one's turn reads the answer log: what is logged now is late for the log's own.
                erase(memstore::FEEDBACK).await;
                log(&held, "xqheldnewanswer".into()).await;
                log(&again, "xqagainnewanswer".into()).await;
            }
            erase(table).await;
        }
        let there = |tag: &str| !files_with(dir.path(), tag).is_empty();
        // Of a deleted record all that was there as the first table was rewritten goes this night, and what was written
        // since the next one, which leaves the released record alone.
        assert!(sent_before != tables[0] || !there("xqheld"), "held at once");
        store.purge_retracted_in(&acme.namespace()).await.unwrap();
        assert!(!there("xqheld"), "{sent_before}: held");
        for old in ["fact", "span", "answer"] {
            assert!(!there(&format!("xqagainold{old}")), "{sent_before}: {old}");
        }
        // Rows the purge had passed by the time the record came again are its new ones.
        for new in ["newfact", "samefact", "newspan", "newanswer", "body"] {
            assert!(there(&format!("xqagain{new}")), "{sent_before}: {new}");
        }
        let current = store.current_episodes(&acme).await.unwrap();
        let ids: Vec<&String> = current.keys().collect();
        assert_eq!(ids, [&again.episode_id], "{sent_before}");
        let bob = memstore::Principal::new("bob@acme.com", &[]);
        let body = store.episode_body(&acme, &bob, &again.episode_id).await;
        assert_eq!(body.unwrap().as_deref(), Some(&b"xqagainbody"[..]));
    }
}

/// A purge that merges a table in the same rewrite deletes the files it replaced, also where the table gained a column
/// after its last write: nothing is left of what it erased, and the rest stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_purge_that_merges_a_table_with_a_new_column_deletes_the_files_it_replaced() {
    let name = "a_purge_that_merges_a_table_with_a_new_column_deletes_the_files_it_replaced";
    if !crate::own_process(&format!("offboarding::{name}")) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let acme = Scope::org("acme").unwrap();
    store.ensure_scope(&acme).await.unwrap();
    let me = memstore::Principal::from_parts("carol@acme.com".into(), vec![]);
    let mut gone = None;
    for tag in ["xqgone", "xqstays"] {
        let e = Episode::new(
            &format!("mail:{tag}"),
            format!("{tag} body").as_bytes(),
            &["*"],
        );
        let fact = Fact::new("deal:x", "says", &format!("{tag} fact")).from_episodes(&[&e]);
        let (one, facts) = (std::slice::from_ref(&e), std::slice::from_ref(&fact));
        store.commit(&acme, "test", one, facts).await.unwrap();
        let cited = json!({"question": format!("{tag} question"), "cited": [fact.fact_id]});
        memstore::qa_log::log(&store, &acme, &me, &cited)
            .await
            .unwrap();
        gone.get_or_insert(e.episode_id);
    }
    let target = AclTarget::Episode(gone.unwrap());
    store
        .retract_episodes(&acme, "test", &target)
        .await
        .unwrap();
    for (table, column) in [
        (memstore::QA_LOG, "replaces"),
        (memstore::FACTS, "time_basis"),
    ] {
        last_written_without(&store.catalog(), &acme, table, column).await;
    }
    let store = Store::new(store.catalog()).with_index_base(store.index_base().to_string());
    let left = |what: &str| files_with(dir.path(), what).len();
    for what in ["fact", "question"] {
        assert!(left(&format!("xqgone {what}")) > 0, "no {what} to erase");
    }
    let mut plan = store.purge_plan(&acme, Duration::ZERO).await.unwrap();
    for table in memstore::offboard::ERASED_TABLES {
        store
            .rewrite_in(
                Some(&acme),
                table,
                true,
                plan.as_mut(),
                &memstore::offboard::quiet,
            )
            .await
            .unwrap_or_else(|e| panic!("{table}: {e:#}"));
    }
    for what in ["fact", "question"] {
        assert_eq!(
            left(&format!("xqgone {what}")),
            0,
            "the erased {what} is in a file"
        );
        assert!(
            left(&format!("xqstays {what}")) > 0,
            "the other {what} went"
        );
    }
}

/// A purge leaves a released record whole while its body was put within the hour, says so, and takes all of it later,
/// also when it stopped between the body and the rows. `forget_source` takes such a record at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_released_record_put_lately_waits_whole_for_a_later_purge_but_not_for_forget_source() {
    let name =
        "a_released_record_put_lately_waits_whole_for_a_later_purge_but_not_for_forget_source";
    if !crate::own_process(&format!("offboarding::{name}")) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let acme = Scope::org("acme").unwrap();
    for scope in [&Scope::Org, &acme] {
        store.ensure_scope(scope).await.unwrap();
    }
    let org = Event::new("test", "org.create", "acme");
    store.append_directory(&[org]).await.unwrap();
    let write = async |source: &str, tag: &str| {
        let e = Episode::new(source, format!("{tag}body").as_bytes(), &["*"]);
        let fact = Fact::new("deal:x", "says", &format!("{tag}fact")).from_episodes(&[&e]);
        let one = std::slice::from_ref(&e);
        store.commit(&acme, "test", one, &[fact]).await.unwrap();
        e
    };
    let left = |tag: &str| {
        ["body", "fact"].map(|what| !files_with(dir.path(), &format!("{tag}{what}")).is_empty())
    };
    let ns = acme.namespace();
    let lately = write("note:lately", "xqlately").await;
    // Beside it, one deleted for good: that goes however lately it was put.
    let held = write("mail:held", "xqheld").await;
    let released = store.retract_released(&acme, "test", "note:").await;
    assert_eq!(released.unwrap().len(), 1);
    let target = AclTarget::Episode(held.episode_id.clone());
    store
        .retract_episodes(&acme, "test", &target)
        .await
        .unwrap();
    let purged = store.purge_retracted_in(&ns).await.unwrap();
    assert_eq!((purged.episodes, purged.left_for_later), (1, 1));
    assert_eq!(left("xqheld"), [false, false]);
    assert_eq!(left("xqlately"), [true, true]);
    assert!(store.current_episodes(&acme).await.unwrap().is_empty());
    // One picked while its body was old, and put again before the purge comes to it: it waits too.
    crate::put_long_ago(dir.path());
    let mut plan = store.purge_plan(&acme, Duration::ZERO).await.unwrap();
    assert_eq!(plan.as_ref().map(|p| p.episodes()), Some(1));
    for file in files_with(dir.path(), "xqlatelybody") {
        std::fs::write(file, "xqlatelybody").unwrap();
    }
    for table in memstore::offboard::ERASED_TABLES {
        store
            .rewrite_in(Some(&acme), table, false, plan.as_mut(), &|_: &str| {})
            .await
            .unwrap();
    }
    assert_eq!(plan.unwrap().episodes(), 0);
    assert!(left("xqlately")[0], "a body put again went");
    // Later, by a purge killed once the bodies went, and the one after it.
    crate::put_long_ago(dir.path());
    // SAFETY: this test runs in a process of its own (`own_process`), and nothing else is under way.
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "stop_before_rewrite=episodes") };
    let stopped = store.purge_retracted_in(&ns).await;
    unsafe { std::env::remove_var("AMPUP_MEMORY_TEST") };
    assert!(format!("{:#}", stopped.unwrap_err()).contains("stop_before_rewrite"));
    assert_eq!(left("xqlately"), [false, false]);
    let row = || files_with(dir.path(), &lately.episode_id);
    assert!(!row().is_empty(), "nothing left for the next purge to find");
    let purged = store.purge_retracted_in(&ns).await.unwrap();
    assert_eq!((purged.episodes, purged.left_for_later), (1, 0));
    write("import:one", "xqimport").await;
    let operator = memstore::people::directory::Actor {
        user: "svc:platform".into(),
        superuser: true,
        ..Default::default()
    };
    let prefix = [AclTarget::SourcePrefix("import:".into())];
    memstore::offboard::forget_sources(&store, &operator, "acme", None, &prefix, "import", false)
        .await
        .unwrap();
    assert_eq!(left("xqimport"), [false, false]);
}

/// Files older than the limit that no table names are deleted, those that hold a note included, and nothing else is:
/// - a save under way since before the limit isn't left naming one: it writes its rows again;
/// - one that lands between the count and the delete keeps its files;
/// - a rewrite under way keeps its files, and lands;
/// - a table is left as it is where names can't be told from strays, however few files it has: another table is at its
///   location, a file it names is written another way than it is listed or isn't listed, or a manifest list of any of
///   its snapshots can't be read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_no_table_names_is_deleted_and_nothing_a_save_or_a_table_needs() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let plain = Store::new(catalog.clone());
    let served = Arc::new(DemoteMidForget {
        aside: Default::default(),
        inner: catalog.clone(),
        store: plain.clone(),
        armed: Default::default(),
        rewrite: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        made: Default::default(),
        dropped: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        resends: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    });
    let acme = Scope::org("acme").unwrap();
    let mut said: Vec<String> = (0..16).map(|n| format!("xqkept{n}")).collect();
    for tag in &said {
        seed(&plain, &acme, tag).await;
    }
    let ident = |scope: &Scope, table: &str| {
        TableIdent::new(NamespaceIdent::new(scope.namespace()), table.into())
    };
    // Whatever `run` does, held at its `nth` update of `table`, and what lets it go on.
    let held = async |scope: &Scope, table: &'static str, nth: usize| {
        let (reached, waits) = tokio::sync::oneshot::channel();
        let (go, held) = tokio::sync::oneshot::channel();
        let ns = ident(scope, table).namespace().clone();
        let hold = Held {
            ns,
            reached,
            go: held,
        };
        *served.late.lock().unwrap() = Some((table, nth, hold));
        (waits, go)
    };
    // A save of a note, held as it commits its record: its files are written, and nothing names them.
    let save = async |scope: &Scope, tag: &'static str| {
        let (waits, go) = held(scope, memstore::EPISODES, 1).await;
        let (store, scope) = (Store::new(served.clone()), scope.clone());
        let run = tokio::spawn(async move {
            let mut note = Episode::new(&format!("notes:{tag}"), tag.as_bytes(), &["*"]);
            // In its row too, which is what the table's files hold.
            note.about = vec![format!("person:{tag}")];
            let fact = Fact::new("deal:slow", "says", tag).from_episodes(&[&note]);
            store.commit(&scope, "test", &[note], &[fact]).await
        });
        waits.await.unwrap();
        (run, go)
    };
    let warehouse = |scope: &Scope| dir.path().join(scope.namespace());
    let rows_with = |scope: &Scope, tag: &str| {
        let mut files = files_with(&warehouse(scope), tag);
        let table = warehouse(scope).join(memstore::EPISODES);
        files.retain(|f| {
            ["data", "metadata"]
                .iter()
                .any(|d| f.starts_with(table.join(d)))
        });
        files
    };
    let (dead, _never) = save(&acme, "xqdead").await;
    dead.abort();
    let (slow, go_slow) = save(&acme, "xqslow").await;
    let (lands, go_lands) = save(&acme, "xqlands").await;
    let (waits, go_rewrite) = held(&acme, memstore::FACTS, 3).await;
    let rewrite = tokio::spawn({
        let (store, scope) = (Store::new(served.clone()), acme.clone());
        async move {
            let quiet = &memstore::offboard::quiet;
            let facts = memstore::FACTS;
            store
                .rewrite_in(Some(&scope), facts, true, None, quiet)
                .await
        }
    });
    waits.await.unwrap();
    // Teams with two notes each and a stray beside them, and something wrong with their episodes' table: before the
    // count, or between it and the delete.
    let team = |name: &str| Scope::team("acme", name).unwrap();
    let mut never = vec![];
    let mixed = [
        "both1",
        "spelled1",
        "unlisted1",
        "unread1",
        "both2",
        "spelled2",
        "unlisted2",
        "unread2",
    ];
    for name in mixed {
        let scope = team(name);
        seed(&plain, &scope, &format!("xqone{name}")).await;
        seed(&plain, &scope, &format!("xqtwo{name}")).await;
        let (stopped, go) = save(&scope, "xqstray").await;
        stopped.abort();
        never.push(go);
        assert!(!rows_with(&scope, "xqstray").is_empty(), "{name}: no stray");
    }
    // Their episodes' data files: the stray, or one of the two that are named.
    let rows = |name: &str, strays: bool| {
        let scope = team(name);
        let stray = rows_with(&scope, "xqstray");
        let mut files = files_with(&warehouse(&scope).join(memstore::EPISODES), "PAR1");
        files.retain(|f| stray.contains(f) == strays);
        files.into_iter().next().unwrap()
    };
    let mix_up = async |name: &str| {
        use iceberg::spec::{DataContentType, DataFileBuilder, DataFileFormat, Struct};
        use iceberg::transaction::{ApplyTransactionAction, Transaction};
        let t = ident(&team(name), memstore::EPISODES);
        let t = catalog.load_table(&t).await.unwrap();
        match name.trim_end_matches(['1', '2']) {
            // Another table is there: the stray may be its.
            "both" => {
                let odd = TableCreation::builder()
                    .name("odd".into())
                    .schema(t.metadata().current_schema().as_ref().clone())
                    .location(t.metadata().location().to_string())
                    .build();
                let ns = t.identifier().namespace();
                catalog.create_table(ns, odd).await.unwrap();
            }
            // The table names the stray, by another path to it.
            "spelled" => {
                let stray = rows(name, true);
                let file = stray.file_name().unwrap().to_str().unwrap();
                let file = DataFileBuilder::default()
                    .content(DataContentType::Data)
                    .file_path(format!("{}/data/../data/{file}", t.metadata().location()))
                    .file_format(DataFileFormat::Parquet)
                    .partition(Struct::empty())
                    .partition_spec_id(0)
                    .record_count(1)
                    .file_size_in_bytes(std::fs::metadata(&stray).unwrap().len())
                    .build()
                    .unwrap();
                let tx = Transaction::new(&t);
                let tx = tx.fast_append().add_data_files([file]).apply(tx).unwrap();
                tx.commit(&*catalog).await.unwrap();
            }
            // A file it names isn't there to be listed.
            "unlisted" => std::fs::remove_file(rows(name, false)).unwrap(),
            // The list of its first snapshot, which isn't its current one, is cut off.
            _ => {
                let first = t.metadata().snapshots().min_by_key(|s| s.sequence_number());
                let first = first.unwrap();
                let current = t.metadata().current_snapshot_id().unwrap();
                assert_ne!(first.snapshot_id(), current);
                let list = first.manifest_list().trim_start_matches("file://");
                let bytes = std::fs::read(list).unwrap();
                std::fs::write(list, &bytes[..bytes.len() / 2]).unwrap();
            }
        }
    };
    for name in &mixed[..4] {
        mix_up(name).await;
    }
    for tag in ["xqdead", "xqslow", "xqlands"] {
        assert!(
            !rows_with(&acme, tag).is_empty(),
            "{tag}: its save wrote nothing"
        );
    }

    // Eight days on.
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 86_400);
    let mut stack = vec![dir.path().to_path_buf()];
    while let Some(at) = stack.pop() {
        match std::fs::read_dir(&at) {
            Ok(entries) => stack.extend(entries.map(|e| e.unwrap().path())),
            Err(_) => {
                let file = std::fs::File::options().write(true).open(at).unwrap();
                file.set_modified(then).unwrap();
            }
        }
    }
    let until = std::time::Instant::now() + std::time::Duration::from_secs(300);
    let mut deleted = vec![];
    let mut landing = Some((lands, go_lands));
    let teams = mixed.map(team);
    for scope in std::iter::once(&acme).chain(&teams) {
        let mut tables = vec![];
        for t in [memstore::EPISODES, memstore::FACTS] {
            tables.push(catalog.load_table(&ident(scope, t)).await.unwrap());
        }
        let (_, found) = plain.count_unnamed(&tables, until).await;
        if let Some((lands, go)) = landing.take() {
            go.send(()).unwrap();
            lands.await.unwrap().unwrap();
        }
        if let Some(name) = mixed[4..].iter().find(|n| team(n) == *scope) {
            mix_up(name).await;
        }
        deleted.push(plain.delete_unnamed(&tables, found, until).await);
    }
    let left = rows_with(&acme, "xqdead");
    assert!(left.is_empty(), "{left:?} {deleted:?}");
    for (name, deleted) in mixed.iter().zip(&deleted[1..]) {
        let left = rows_with(&team(name), "xqstray");
        assert!(!left.is_empty(), "{name}: {deleted:?}");
    }
    go_slow.send(()).unwrap();
    slow.await.unwrap().unwrap();
    go_rewrite.send(()).unwrap();
    rewrite.await.unwrap().unwrap();

    let store = Store::new(catalog);
    let who = memstore::Principal::new("alice@acme.com", &[]);
    let read = store.read(&acme, &who, None).await;
    let mut read: Vec<String> = (read.expect("a table names a file that was deleted"))
        .into_iter()
        .map(|f| f.value)
        .collect();
    read.sort();
    said.extend(["xqslow".to_string(), "xqlands".into()]);
    said.sort();
    assert_eq!(read, said);
    let notes = store.current_episodes(&acme).await;
    let notes = notes.expect("the records' table names a file that was deleted");
    assert_eq!(notes.len(), said.len());
}

/// A checked commit that landed, though it was told it didn't and the ledger's history no longer shows it, is found in
/// the ledger itself: it answers as committed and keeps its text, which taking back would leave its record without.
#[tokio::test(flavor = "multi_thread")]
async fn a_checked_commit_whose_answer_was_lost_keeps_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let plain = crate::local_store(dir.path()).await;
    let (acme, globex) = (Scope::org("acme").unwrap(), Scope::org("globex").unwrap());
    for scope in [&Scope::Org, &acme, &globex] {
        plain.ensure_scope(scope).await.unwrap();
    }
    let loses = Arc::new(DemoteMidForget {
        aside: Default::default(),
        inner: plain.catalog(),
        store: plain.clone(),
        armed: Default::default(),
        rewrite: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        made: Default::default(),
        dropped: Default::default(),
        resends: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
    });
    let store = Store::new(loses.clone());
    let e = Episode::new("note:kept", b"xqkeptbody", &["*"]).version_of("notes/xqkept");
    *loses.loses.lock().unwrap() = Some(globex);
    // It lands only while the document has no version: its own, once landed, says that has changed.
    let holds = |vis: &memstore::Vis| vis.document_versions("notes/xqkept").is_empty();
    let one = std::slice::from_ref(&e);
    let done = store
        .commit_checked(&acme, "test", one, &[], &holds, None, &|_| true)
        .await
        .unwrap();
    assert!(loses.loses.lock().unwrap().is_none(), "no answer was lost");
    for s in [&store, &plain] {
        let ids = vec![e.episode_id.clone()];
        let bodies = s.episode_bodies(&acme, ids).await.unwrap();
        assert_eq!(bodies.len(), 1, "a saved record lost its text");
    }
    assert_eq!(done, memstore::Checked::Committed);
}

/// A delete by source takes a message appended to the session that had arrived by then and still waits to be written:
/// the first time, when the source is deleted again, and where it is the session's first. What arrives after a delete
/// is kept, though the delete was timed by a clock an hour ahead. An append under way while another server forgets an
/// earlier message of the session doesn't write that one again.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_or_a_forget_takes_what_an_append_on_its_way_would_write() {
    if !crate::own_process(
        "offboarding::a_delete_or_a_forget_takes_what_an_append_on_its_way_would_write",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let rows = dir.path().join("rows");
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_EXTRACT", "off");
        let pause = format!("pause_checked={}", rows.display());
        std::env::set_var("AMPUP_MEMORY_TEST", pause);
    }
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = crate::isolation::start_idp().await;
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    // Two servers of the one store.
    let mut urls = vec![];
    for _ in 0..2 {
        let auth = TokenAuth::new(Some(&keys.to_string()), None)
            .unwrap()
            .allow_local_issuers()
            .with_oidc(
                OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                    .await
                    .unwrap(),
            );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let s = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve_with(
            listener.local_addr().unwrap().port(),
            Scope::Org,
            vec![],
            Options {
                listener: Some(listener),
                catalog: Some(store.catalog()),
                index_base: Some(store.index_base().into()),
                token_auth: Some(auth),
                ..Default::default()
            },
        ));
        let up = Instant::now();
        while reqwest::get(&s).await.is_err() {
            assert!(up.elapsed() < Duration::from_secs(30), "never came up");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        urls.push(s);
    }
    let (s, s2) = (urls[0].clone(), urls[1].clone());
    let org = json!({"op": "create_org", "org": "acme", "admin": "amy@acme.com"});
    let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &org).await;
    assert_eq!(status, 200, "{body}");
    let amy = crate::isolation::id_token(&issuer, "amy@acme.com");
    let append = |session: &str, id: &str| {
        let (url, amy) = (format!("{s}/turns?org=acme"), amy.clone());
        let req = json!({"app": "helpdesk", "session_id": session, "repo": "launch",
            "messages": [{"id": id, "role": "user", "content": format!("xqway{id}")}]});
        async move {
            let (status, body) = post(&url, &amy, &req).await;
            assert_eq!(status, 200, "{body}");
            serde_json::from_str::<Value>(&body).unwrap()
        }
    };
    let read = async |session: &str| {
        let req = json!({"app": "helpdesk", "session_id": session, "limit": 200});
        let (status, body) = post(&format!("{s}/turns/read?org=acme"), &amy, &req).await;
        assert_eq!(status, 200, "{body}");
        body
    };
    // An append whose rows are written, and whose commit waits while the file is there.
    let reached = rows.with_extension("reached");
    let hold = |session: &str, id: &str| {
        let _ = std::fs::remove_file(&reached);
        std::fs::write(&rows, "").unwrap();
        tokio::spawn(append(session, id))
    };
    let held = async |waits: &tokio::task::JoinHandle<Value>, id: &str| {
        let began = Instant::now();
        while !reached.exists() {
            let long = began.elapsed() > Duration::from_secs(10);
            assert!(
                !long && !waits.is_finished(),
                "{id}: {reached:?} never came"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let acme = Scope::org("acme").unwrap();
    // Another server, its clock an hour ahead of this one's.
    let other = Store::new(store.catalog()).with_clock_offset(Duration::from_secs(3600), true);
    for (round, session) in [("a", "s-way"), ("b", "s-way"), ("c", "s-new")] {
        let source = format!(
            "mcp:remember_memory:amy@acme.com:memstore:transcript:helpdesk:launch:{session}"
        );
        if round != "c" {
            // It arrives after the last delete, if any, and is kept.
            let v = append(session, &format!("{round}kept")).await;
            assert_eq!(v["stored"], 1, "round {round}: {v}");
            assert!(read(session).await.contains(&format!("xqway{round}kept")));
        }
        // The next one's commit waits while the source is deleted.
        let waits = hold(session, &format!("{round}late"));
        held(&waits, round).await;
        let target = AclTarget::Source(source);
        other
            .retract_episodes(&acme, "test", &target)
            .await
            .unwrap();
        std::fs::remove_file(&rows).unwrap();
        let v = waits.await.unwrap();
        assert_eq!(
            (&v["stored"], &v["messages"][0]["forgotten"]),
            (&json!(0), &json!(true)),
            "round {round}: {v}"
        );
        assert!(!read(session).await.contains("xqway"), "round {round}");
    }
    let v = append("s-way", "last").await;
    assert_eq!(v["stored"], 1, "{v}");
    assert!(read("s-way").await.contains("xqwaylast"));
    let files: usize = ["xqwayalate", "xqwayblate", "xqwayclate"]
        .map(|text| files_with(dir.path(), text).len())
        .iter()
        .sum();
    assert_eq!(files, 0, "a message taken on its way is still stored");
    // Forgotten through the other server while an append waits to write their block again.
    append("s-forget", "first").await;
    // The other server knows who she is, and the session, before anything waits.
    let began = Instant::now();
    loop {
        let req = json!({"app": "helpdesk", "session_id": "s-forget", "limit": 200});
        let (status, body) = post(&format!("{s2}/turns/read?org=acme"), &amy, &req).await;
        if status == 200 && body.contains("xqwayfirst") {
            break;
        }
        assert!(began.elapsed() < Duration::from_secs(15), "{status} {body}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let waits = hold("s-forget", "second");
    held(&waits, "second").await;
    let req = json!({"app": "helpdesk", "session_id": "s-forget", "seq": 1});
    let (status, body) = post(&format!("{s2}/turns/forget?org=acme"), &amy, &req).await;
    assert!(
        status == 200 && body.contains("\"forgotten\":true"),
        "{status} {body}"
    );
    std::fs::remove_file(&rows).unwrap();
    let v = waits.await.unwrap();
    assert_eq!(v["messages"][0]["seq"], 2, "{v}");
    let now = read("s-forget").await;
    assert!(
        now.contains("xqwaysecond") && !now.contains("xqwayfirst"),
        "{now}"
    );
    // The append's try before the forget put both in one text: only the block as it was before stays, for a purge.
    let both = files_with(dir.path(), "xqwayfirst");
    assert_eq!(
        both.len(),
        1,
        "a forgotten message is stored again: {both:?}"
    );
}

/// A forget finds the orgs there are when it begins, those made on another server just before too: with no org named, and
/// with that org named. An admin made a member on another server just before deletes no source.
#[tokio::test(flavor = "multi_thread")]
async fn a_forget_begins_with_the_directory_as_another_server_just_left_it() {
    if !crate::own_process(
        "offboarding::a_forget_begins_with_the_directory_as_another_server_just_left_it",
    ) {
        return;
    }
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        // Neither server reads the directory again unless it asks for it as it is now.
        std::env::set_var("AMPUP_MEMORY_MAX_STALENESS_MS", "600000");
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let urls = servers(&store, &issuer, vec![store.catalog(), store.catalog()]).await;
    let (a, b) = (urls[0].as_str(), urls[1].as_str());
    let bea = id_token(&issuer, "bea@acme.com");
    for (org, named) in [("one", None), ("two", Some("two"))] {
        // The first server has read the directory before the org is made.
        admin(a, json!({"op": "show"})).await;
        for req in [
            json!({"op": "create_org", "org": org, "admin": "alice@acme.com"}),
            json!({"op": "add_member", "org": org, "user": "bea@acme.com", "role": "member"}),
        ] {
            admin(b, req).await;
        }
        let word = format!("xqjust{org}x");
        let note = json!({"source": "notes", "body": word, "for": "team"});
        let (status, said) = post(&format!("{b}/remember?org={org}"), &bea, &note).await;
        assert_eq!(status, 200, "{said}");
        assert!(!files_with(dir.path(), &word).is_empty());
        let forget = json!({"op": "forget_user", "org": named, "user": "bea@acme.com"});
        let (status, said) = admin_as(a, ADMIN_KEY, forget).await;
        println!("{org}: {status} {said}");
        assert_eq!(status, 200, "{org}: {said}");
        assert_eq!(
            files_with(dir.path(), &word),
            Vec::<PathBuf>::new(),
            "{org}: {said}"
        );
        let now = memstore::people::directory::Directory::fresh(&store)
            .await
            .unwrap();
        assert!(!now.orgs[org].members.contains_key("bea@acme.com"), "{org}");
    }
    // The first server knows alice as an admin of this one: it made it.
    let (org, word) = ("three", "xqjustthreex");
    admin(
        a,
        json!({"op": "create_org", "org": org, "admin": "alice@acme.com"}),
    )
    .await;
    let scope = Scope::org(org).unwrap();
    for n in ["1", "2"] {
        let doc = Episode::new(
            &format!("doc:rules/{n}"),
            format!("{word} {n}").as_bytes(),
            &["*"],
        );
        store.commit(&scope, "test", &[doc], &[]).await.unwrap();
    }
    let alice = id_token(&issuer, "alice@acme.com");
    let delete =
        |n: &str| json!({"op": "forget_source", "org": org, "sources": [format!("doc:rules/{n}")]});
    let (status, said) = admin_as(a, &alice, delete("1")).await;
    assert_eq!(status, 200, "{said}");
    assert!(files_with(dir.path(), &format!("{word} 1")).is_empty());
    admin(a, json!({"op": "show", "org": org})).await;
    for (user, role) in [("dan@acme.com", "admin"), ("alice@acme.com", "member")] {
        admin(
            b,
            json!({"op": "add_member", "org": org, "user": user, "role": role}),
        )
        .await;
    }
    let (status, said) = admin_as(a, &alice, delete("2")).await;
    println!("{org}: {status} {said}");
    assert_eq!(status, 403, "{said}");
    assert!(!files_with(dir.path(), &format!("{word} 2")).is_empty());
}

/// Nobody is added to an org again before their forget there is done, by whichever change, on whichever server, and what
/// they save once it is done stays: while it runs, and once it stopped, until it is run again, also by a server started
/// since. An import leaves them out, says so and applies the rest. Someone who may not add them is told nothing of it.
/// Of two forgets the first to end ends both, and the other stops. So does one whose org is made again meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn someone_is_added_again_only_once_their_forget_is_done() {
    if !crate::own_process("offboarding::someone_is_added_again_only_once_their_forget_is_done") {
        return;
    }
    let stop = |at: &str| {
        // SAFETY: this test runs in a process of its own (`own_process`), and nothing else reads this while it changes.
        unsafe { std::env::set_var("AMPUP_MEMORY_TEST", at) }
    };
    // SAFETY: as above.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        std::env::set_var("AMPUP_MEMORY_MAX_STALENESS_MS", "200");
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let slow = DemoteMidForget::on(store.catalog());
    let urls = servers(&store, &issuer, vec![slow.clone(), store.catalog()]).await;
    let (a, b) = (urls[0].clone(), urls[1].as_str());
    let (bea, dan) = (
        id_token(&issuer, "bea@acme.com"),
        id_token(&issuer, "dan@acme.com"),
    );
    let forget = |org: &str| json!({"op": "forget_user", "org": org, "user": "bea@acme.com"});
    let add = |org: &str| json!({"op": "add_member", "org": org, "user": "bea@acme.com", "role": "member"});
    let make = async |org: &str| {
        for req in [
            json!({"op": "create_org", "org": org, "admin": "alice@acme.com"}),
            json!({"op": "create_team", "org": org, "team": "core"}),
            json!({"op": "add_member", "org": org, "user": "dan@acme.com", "role": "member"}),
            add(org),
        ] {
            admin(b, req).await;
        }
        // Until the first server, which is asked to forget her, has read of it too: of this org, where one of the name was
        // there before, as she is a member of it.
        let t = Instant::now();
        loop {
            let held = &admin(&a, json!({"op": "show", "org": org})).await["view"];
            if !held["members"]["bea@acme.com"].is_null() {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(20), "{org}: {held}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    // Saved by her, on the second server, once it has read that she is a member.
    let save = async |org: &str, said: &str| {
        let t = Instant::now();
        let body = json!({"source": "notes", "body": said, "for": "team"});
        loop {
            let (st, got) = post(&format!("{b}/remember?org={org}"), &bea, &body).await;
            if st == 200 {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(20), "{org}: {st} {got}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let kept = |org: &str, word: &str| {
        let of = format!("memory_org_{org}");
        let files = files_with(dir.path(), word);
        files.iter().any(|f| f.display().to_string().contains(&of))
    };
    // The first server's forget of her, held as it marks that it began, until what comes with it is let go of.
    let held = async |org: &str| {
        let (reached, there) = tokio::sync::oneshot::channel();
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        *slow.late.lock().unwrap() = Some((
            memstore::LEDGER,
            1,
            Held {
                ns: NamespaceIdent::new(memstore::SYSTEM_NS.into()),
                reached,
                go: wait,
            },
        ));
        let (a, req) = (a.clone(), forget(org));
        let running = tokio::spawn(async move { admin_as(&a, ADMIN_KEY, req).await });
        tokio::time::timeout(Duration::from_secs(20), there)
            .await
            .expect("never held")
            .unwrap();
        (running, go)
    };
    let refused = async |org: &str, req: Value| {
        let (st, said) = admin_as(b, ADMIN_KEY, req.clone()).await;
        let v: Value = serde_json::from_str(&said).unwrap_or_default();
        assert_eq!(
            (st, &v["code"]),
            (409, &json!("forget_unfinished")),
            "{org} {req}: {said}"
        );
        assert!(
            said.contains("bea@acme.com") && said.contains("run it again"),
            "{said}"
        );
    };

    // While it runs.
    make("run").await;
    save("run", "xqfirst").await;
    let (running, go) = held("run").await;
    let to_team = json!({"op": "add_to_team", "org": "run", "team": "core", "users": ["dan@acme.com", "bea@acme.com"]});
    let invite = json!({"op": "invite", "org": "run", "members": [{"user": "Bea@acme.com"}]});
    for req in [add("run"), to_team, invite] {
        refused("run", req.clone()).await;
        let (st, said) = admin_as(b, &dan, req).await;
        assert!(st == 403 && !said.contains("forget"), "{st} {said}");
    }
    let import = json!({"op": "sync", "org": "run", "keep_absent": false, "members": [
        {"user": "alice@acme.com", "role": "admin", "teams": []},
        {"user": "bea@acme.com", "role": "member", "teams": ["core"]},
        {"user": "carl@acme.com", "role": "member", "teams": ["core"]}]});
    let mut dry = import.clone();
    dry["dry_run"] = json!(true);
    for req in [dry, import.clone()] {
        let said = admin(b, req).await;
        let left = said["left_out"].as_array().unwrap();
        assert!(
            left.len() == 1 && left[0]["user"] == "bea@acme.com",
            "{said}"
        );
        let changes = said["changes"].to_string();
        assert!(
            changes.contains("carl@acme.com") && !changes.contains("bea@"),
            "{said}"
        );
    }
    let members = async |org: &str| {
        let dir = Directory::fresh(&Store::new(store.catalog()))
            .await
            .unwrap();
        let of = &dir.orgs[org];
        let team = of.teams["core"].contains("bea@acme.com");
        (of.members.keys().cloned().collect::<Vec<_>>(), team)
    };
    assert_eq!(
        members("run").await,
        (vec!["alice@acme.com".into(), "carl@acme.com".into()], false)
    );
    go.send(()).unwrap();
    let (st, said) = running.await.unwrap();
    assert_eq!(st, 200, "{said}");
    assert!(!kept("run", "xqfirst"));

    // Once it is done: the same import adds her, and what she saves stays.
    let said = admin(b, import).await;
    assert!(said["left_out"].is_null(), "{said}");
    assert!(members("run").await.1);
    save("run", "xqback").await;
    assert!(kept("run", "xqback"));

    // Cut short, at each step: not until it is run again, by a server started since.
    for at in ["before", "after", "last"] {
        make(at).await;
        save(at, "xqfirst").await;
        stop(&format!("stop_forget={at}"));
        let (st, said) = admin_as(&a, ADMIN_KEY, forget(at)).await;
        stop("");
        assert_eq!(st, 503, "{at}: {said}");
        refused(at, add(at)).await;
        let anew = servers(&store, &issuer, vec![store.catalog()]).await;
        let (st, said) = admin_as(&anew[0], ADMIN_KEY, add(at)).await;
        assert_eq!(st, 409, "{at}: {said}");
        admin(&anew[0], forget(at)).await;
        admin(b, add(at)).await;
        save(at, "xqback").await;
        assert!(!kept(at, "xqfirst") && kept(at, "xqback"), "{at}");
    }

    // Two at once: the first to end ends both, whether the other was cut short or still runs, which then stops.
    for (org, at) in [("two", "stop_forget=after"), ("both", "")] {
        make(org).await;
        save(org, "xqfirst").await;
        let (running, go) = held(org).await;
        stop(at);
        let (st, said) = admin_as(b, ADMIN_KEY, forget(org)).await;
        stop("");
        let cut = !at.is_empty();
        assert_eq!(st, if cut { 503 } else { 200 }, "{said}");
        let back = async || {
            admin(b, add(org)).await;
            save(org, "xqback").await;
        };
        match cut {
            true => refused(org, add(org)).await,
            false => back().await,
        }
        go.send(()).unwrap();
        let (st, said) = running.await.unwrap();
        assert_eq!((st, said.contains("another run")), (200, !cut), "{said}");
        if cut {
            back().await;
        }
        assert!(!kept(org, "xqfirst") && kept(org, "xqback"), "{org}");
    }

    // Its org deleted and made again.
    make("anew").await;
    save("anew", "xqfirst").await;
    let (running, go) = held("anew").await;
    admin(
        b,
        json!({"op": "delete_org", "org": "anew", "confirm": "anew"}),
    )
    .await;
    make("anew").await;
    save("anew", "xqback").await;
    go.send(()).unwrap();
    let (st, said) = running.await.unwrap();
    assert!(st == 409 && said.contains("org_gone"), "{st} {said}");
    assert!(!kept("anew", "xqfirst") && kept("anew", "xqback"));
}

/// Nothing begun in a person's name before their forget is saved after it, held at whichever step while another server
/// forgets them, though they are invited again before it goes on: a note, one in a team, appended messages, a question,
/// a vote, what the engine read of theirs, and what a platform sent for them alone. Its sender is told so, and none of
/// it is left in storage. What they begin once invited again is saved at once. A forget that stopped before its mark, or
/// right after, is finished by the next one. The mark is no commit of any scope's, and an org's clear, a team's purge
/// and a compaction keep it; the org's delete takes it.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_begun_before_a_forget_is_saved_in_their_name_after_it() {
    use crate::isolation::{ACME_KEY, platform_call, platform_servers};
    use memstore::forgets::Begun;
    if !crate::own_process(
        "offboarding::nothing_begun_before_a_forget_is_saved_in_their_name_after_it",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (rows, ledger) = (dir.path().join("rows"), dir.path().join("ledger"));
    let settings = format!(
        "pause_before_bodies={};pause_before_ledger={}",
        rows.display(),
        ledger.display()
    );
    let stop = |at: &str| {
        // SAFETY: this test runs in a process of its own (`own_process`), and nothing else reads this while it changes.
        unsafe { std::env::set_var("AMPUP_MEMORY_TEST", format!("{settings}{at}")) }
    };
    stop("");
    // SAFETY: as above.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        std::env::set_var("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600");
        // Short beside the time between a server's own reads of the directory.
        std::env::set_var("AMPUP_MEMORY_MAX_STALENESS_MS", "200");
    }
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let urls = servers(&store, &issuer, vec![store.catalog(), store.catalog()]).await;
    let (a, b) = (urls[0].as_str(), urls[1].as_str());
    let bea = id_token(&issuer, "bea@acme.com");
    let who = memstore::Principal::new("bea@acme.com", &[]);
    let send = |s: &str, path: String, body: Value| {
        let (url, bea) = (format!("{s}{path}"), bea.clone());
        tokio::spawn(async move { post(&url, &bea, &body).await })
    };
    let note = |said: &str| json!({"source": "notes", "body": said, "for": "team"});
    let forget = |org: &str| json!({"op": "forget_user", "org": org, "user": "bea@acme.com"});
    let invite = |org: &str| json!({"op": "add_member", "org": org, "user": "bea@acme.com", "role": "member"});
    let orgs: Vec<String> = (0..12).map(|n| format!("o{n}")).collect();
    for org in orgs
        .iter()
        .map(String::as_str)
        .chain(["before", "after", "last", "session", "kept"])
    {
        admin(
            a,
            json!({"op": "create_org", "org": org, "admin": "alice@acme.com"}),
        )
        .await;
        admin(a, invite(org)).await;
        admin(a, json!({"op": "create_team", "org": org, "team": "core"})).await;
        admin(
            a,
            json!({"op": "add_to_team", "org": org, "team": "core", "users": ["bea@acme.com"]}),
        )
        .await;
    }
    // Her first note there, once the other server has read of them.
    let make = async |org: &str| {
        let t = Instant::now();
        loop {
            let (st, said) = send(b, format!("/remember?org={org}"), note("xqfirst"))
                .await
                .unwrap();
            if st == 200 {
                let v = serde_json::from_str::<Value>(&said).unwrap();
                return v["episode_id"].as_str().unwrap().to_string();
            }
            assert!(t.elapsed() < Duration::from_secs(20), "{org}: {st} {said}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    let reached = async |at: &Path| {
        let t = Instant::now();
        while !at.with_extension("reached").exists() {
            assert!(t.elapsed() < Duration::from_secs(20), "never held");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::fs::remove_file(at.with_extension("reached")).unwrap();
    };
    let ways = [
        ("note", &rows),
        ("note", &ledger),
        ("team", &rows),
        ("turns", &rows),
        ("turns", &ledger),
        ("question", &rows),
        ("question", &ledger),
        ("vote", &rows),
        ("vote", &ledger),
        ("profile", &rows),
        ("engine", &rows),
        ("engine", &ledger),
    ];
    for (n, (way, at)) in ways.into_iter().enumerate() {
        let case = format!("{way} held at {}", at.file_name().unwrap().display());
        let org = orgs[n].clone();
        let (scope, first) = (Scope::org(&org).unwrap(), make(&org).await);
        // The engine's own server, and hers for what has no route of its own.
        let engine = Store::new(store.catalog());
        let began = engine
            .directory_loaded_after(Some(Instant::now()))
            .await
            .unwrap()
            .last_at;
        // The tables a first write makes are there.
        engine.ensure_scope(&scope).await.unwrap();
        let pin = engine.pin(&scope, memstore::MAIN).await.unwrap();
        let fact = pin.read(&engine, &who, None).await.unwrap()[0]
            .fact_id
            .to_string();
        std::fs::write(at, "").unwrap();
        let (e, s, w) = (engine.clone(), scope.clone(), who.clone());
        let asks = |f: std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>| {
            tokio::spawn(async move {
                match memstore::log_org::since(Some(Begun::At(began)), f).await {
                    Ok(()) => (200, "saved".to_string()),
                    Err(e) => (403, format!("{e:#}")),
                }
            })
        };
        let held = match way {
            "note" => send(b, format!("/remember?org={org}"), note("xqheld")),
            "team" => send(b, format!("/remember?org={org}&team=core"), note("xqheld")),
            "turns" => send(
                b,
                format!("/turns?org={org}"),
                json!({"app": "helpdesk", "session_id": "s1", "messages": [{"id": "m1", "role": "user", "content": "xqheld"}]}),
            ),
            "question" => asks(Box::pin(async move {
                let row = json!({"question": "xqheld?", "answer": "yes"});
                memstore::qa_log::log(&e, &s, &w, &row).await.map(|_| ())
            })),
            "vote" => asks(Box::pin(async move {
                let vote = json!({"fact_id": fact, "signal": "positive", "reason": "xqheld"});
                memstore::feedback::give(&e, &s, &w, true, &vote)
                    .await
                    .map(|_| ())
            })),
            "profile" => tokio::spawn(memstore::log_org::with(None, async move {
                let source = "mcp:remember_memory:bea@acme.com:memstore:profile";
                let profile = Episode::new(source, b"xqheld", &["user:bea@acme.com"]);
                match e.commit(&s, "ampup-memory", &[profile], &[]).await {
                    Ok(_) => (200, "saved".to_string()),
                    Err(e) => (503, format!("{e:#}")),
                }
            })),
            _ => tokio::spawn(memstore::log_org::with(None, async move {
                let mut fact = Fact::new("project:x", "status", "xqheld");
                fact.source_episodes = [first.as_str().into()].into();
                fact.quote = Some("xqheld".into());
                let read = [memstore::Extraction {
                    episode_id: first.as_str().into(),
                    extractor: "llm:test@v1".into(),
                    facts: 1,
                    tokens: None,
                    usd: None,
                }];
                let actor = "llm:test@v1";
                match e
                    .commit_extracted(&s, actor, &[fact], &read, &[], None)
                    .await
                {
                    Ok(_) => (200, "saved".to_string()),
                    Err(e) => (503, format!("{e:#}")),
                }
            })),
        };
        reached(at).await;
        admin(a, forget(&org)).await;
        admin(a, invite(&org)).await;
        std::fs::remove_file(at).unwrap();
        let (status, said) = held.await.unwrap();
        assert!(
            status >= 400 && said.contains("nothing was saved"),
            "{case}: {status} {said}"
        );
        assert_eq!(
            status == 403,
            !matches!(way, "engine" | "profile"),
            "{case}: {status} {said}"
        );
        assert_eq!(
            files_with(dir.path(), "xqheld"),
            Vec::<PathBuf>::new(),
            "{case}"
        );
        // Both servers have the invitation: the forget's own, and the one that refused, which read of it to do so.
        for s in [a, b]
            .iter()
            .take(1 + usize::from(matches!(way, "note" | "team" | "turns")))
        {
            // The other may not have read of the invitation yet: it does within seconds. Once it lets them in, it saves.
            let t = Instant::now();
            loop {
                let path = format!("/remember?org={org}");
                let (status, said) = send(s, path, note("xqlater")).await.unwrap();
                let lags =
                    *s == b && said.contains("is not a member") && t.elapsed().as_secs() < 20;
                if !lags {
                    assert_eq!(status, 200, "{case}: {said}");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }

    // A session a server holds for its next write to the log.
    make("session").await;
    let task = json!({"context": "Find out why the xqheld alert fires every night"});
    let (st, said) = send(b, "/sessions?org=session".into(), task).await.unwrap();
    assert_eq!(st, 200, "{said}");
    admin(a, forget("session")).await;
    admin(a, invite("session")).await;
    memstore::sessions::flush().await.unwrap();
    assert_eq!(files_with(dir.path(), "xqheld"), Vec::<PathBuf>::new());
    // Back in the org, what they do is kept.
    let (st, said) = send(
        a,
        "/sessions?org=session".into(),
        json!({"context": "Find out why the xqback alert fires every night"}),
    )
    .await
    .unwrap();
    assert_eq!(st, 200, "{said}");
    memstore::sessions::flush().await.unwrap();
    assert!(!files_with(dir.path(), "xqback").is_empty());
    let id = serde_json::from_str::<Value>(&said).unwrap()["session_id"].clone();
    let end = json!({"session_id": id, "outcome": "success", "transcript": "User: find out why xqended fires\n\nClaude: on it\n\nUser: thanks"});
    let (st, said) = send(a, "/sessions/end?org=session".into(), end)
        .await
        .unwrap();
    assert_eq!(st, 200, "{said}");
    memstore::sessions::flush().await.unwrap();
    assert!(!files_with(dir.path(), "xqended").is_empty());
    let turn = json!({"app": "helpdesk", "session_id": "s1", "messages": [{"id": "m1", "role": "user", "content": "xqturn"}]});
    let (st, said) = send(a, "/turns?org=session".into(), turn).await.unwrap();
    assert_eq!(st, 200, "{said}");
    let (st, said) = send(a, "/remember?org=session".into(), note("xqvoted"))
        .await
        .unwrap();
    assert_eq!(st, 200, "{said}");
    let (seen, scope) = (Store::new(store.catalog()), Scope::org("session").unwrap());
    let pin = seen.pin(&scope, memstore::MAIN).await.unwrap();
    let id = pin.read(&seen, &who, None).await.unwrap()[0]
        .fact_id
        .to_string();
    let vote = json!({"fact_id": id, "signal": "positive", "reason": "xqvote"});
    let (st, said) = send(a, "/feedback?org=session".into(), vote).await.unwrap();
    assert_eq!(st, 200, "{said}");
    // And a delete in a task of its own, as an admin.
    let role =
        json!({"op": "add_member", "org": "session", "user": "bea@acme.com", "role": "admin"});
    admin(a, role).await;
    let source = "mcp:remember_memory:bea@acme.com:notes";
    let gone = json!({"op": "forget_source", "org": "session", "sources": [source]});
    let (st, said) = admin_as(a, &bea, gone).await;
    assert_eq!(st, 200, "{said}");
    assert!(said.contains("\"current\":1"), "{said}");

    // A server that read of the forget before it was over, and reads of its end and the invitation as it lets them in,
    // saves what they send. So it is where a server from before `Org::forgetting` let them in before the end.
    for earlier in [false, true, false] {
        stop(";stop_forget=after");
        assert!(admin_as(a, ADMIN_KEY, forget("session")).await.0 >= 400);
        stop("");
        let to_b = async |said: &str| {
            let path = "/remember?org=session".to_string();
            send(b, path, note(said)).await.unwrap()
        };
        let t = Instant::now();
        while !to_b("xqout").await.1.contains("is not a member") {
            assert!(t.elapsed() < Duration::from_secs(20), "still let in");
        }
        if earlier {
            let add = Event::new("svc:platform", "member.add", "session").user("bea@acme.com");
            store.append_directory(&[add]).await.unwrap();
        } else {
            admin(a, forget("session")).await;
            admin(a, invite("session")).await;
        }
        // Past the time for which it asks no one.
        tokio::time::sleep(Duration::from_millis(250)).await;
        let mut got = to_b("xqin").await;
        while got.1.contains("is not a member") && t.elapsed() < Duration::from_secs(20) {
            tokio::time::sleep(Duration::from_millis(250)).await;
            got = to_b("xqin").await;
        }
        assert_eq!(got.0, 200, "{}", got.1);
    }

    // Stopped on either side of its mark, or before its last step, with a write of theirs held: nothing is left once it is
    // run again.
    for (org, at) in [
        ("before", ";stop_forget=before"),
        ("after", ";stop_forget=after"),
        ("last", ";stop_forget=last"),
    ] {
        make(org).await;
        std::fs::write(&rows, "").unwrap();
        let held = send(b, format!("/remember?org={org}"), note("xqheld"));
        reached(&rows).await;
        stop(at);
        let (st, said) = admin_as(a, ADMIN_KEY, forget(org)).await;
        let words = format!("out of org {org}, but what they wrote there isn't all deleted yet");
        assert!(st == 503 && said.contains(&words), "{org}: {st} {said}");
        stop("");
        // Not forgotten until it is finished: a platform's user would be another member by then.
        let forgotten = async || {
            let dir = Directory::fresh(&Store::new(store.catalog())).await;
            dir.unwrap().orgs[org].forgotten.contains("bea@acme.com")
        };
        assert!(!forgotten().await, "{org}: forgotten before it is finished");
        std::fs::remove_file(&rows).unwrap();
        if org == "after" {
            // Until it is over, what another begins to write of them is refused too.
            let feed = Store::new(store.catalog());
            let now = feed.directory_loaded_after(Some(Instant::now()));
            let began = Some(Begun::At(now.await.unwrap().last_at));
            let scope = Scope::org(org).unwrap();
            let source = "mcp:remember_memory:bea@acme.com:notes";
            let theirs = [Episode::new(source, b"xqheld", &["*"])];
            let sent = feed.commit(&scope, "svc:feed", &theirs, &[]);
            let why = memstore::log_org::since(began, sent).await.unwrap_err();
            assert!(why.to_string().contains("nothing was saved"), "{why:#}");
        }
        let (status, said) = held.await.unwrap();
        assert_eq!(status == 200, org == "before", "{org}: {status} {said}");
        admin(a, forget(org)).await;
        assert!(forgotten().await, "{org}");
        for word in ["xqheld", "xqfirst"]
            .iter()
            .filter(|w| **w == "xqheld" || org != "before")
        {
            let left = files_with(dir.path(), word);
            assert!(
                !left.iter().any(|f| f
                    .display()
                    .to_string()
                    .contains(&format!("memory_org_{org}"))),
                "{org} {word}: {left:?}"
            );
        }
    }

    // The mark.
    let marks = async || {
        let rows = store
            .side_rows_now(memstore::SYSTEM_NS, memstore::LEDGER)
            .await
            .unwrap();
        let scopes = rows.iter().flat_map(|b| memstore::strings(b, "scope"));
        scopes.filter(|s| s == "forgets_kept").count()
    };
    make("kept").await;
    let kept = Scope::org("kept").unwrap();
    admin(a, forget("kept")).await;
    assert_eq!(marks().await, 1);
    let stood = async || {
        let s = Store::new(store.catalog());
        let mut heads = s
            .visibility(&kept, memstore::MAIN)
            .await
            .unwrap()
            .heads()
            .to_vec();
        heads.sort();
        (heads, s.scope_versions().await.unwrap()[&kept.namespace()])
    };
    let was = stood().await;
    // Of someone who wrote nothing here: a mark, and no commit.
    admin(
        a,
        json!({"op": "forget_user", "org": "kept", "user": "dan@acme.com"}),
    )
    .await;
    assert_eq!((stood().await, marks().await), (was, 2));
    store
        .compact_ledger(&memstore::offboard::quiet)
        .await
        .unwrap();
    admin(
        a,
        json!({"op": "purge_team", "org": "kept", "team": "core", "confirm": "core"}),
    )
    .await;
    store
        .compact_ledger(&memstore::offboard::quiet)
        .await
        .unwrap();
    admin(
        a,
        json!({"op": "clear_org", "org": "kept", "confirm": "kept"}),
    )
    .await;
    assert_eq!(marks().await, 2);
    admin(
        a,
        json!({"op": "delete_org", "org": "kept", "confirm": "kept"}),
    )
    .await;
    assert_eq!(marks().await, 0);

    // What a platform sent for one of its users alone.
    let pdir = tempfile::tempdir().unwrap();
    let (urls, store) = platform_servers(pdir.path(), 1).await;
    let user = [("x-memstore-tenant", "t_sent"), ("x-memstore-user", "u1")];
    let call = async |path: &str, body: Value| {
        let post = reqwest::Method::POST;
        let (status, said) =
            platform_call(&urls[0], post, path, ACME_KEY, &user, Some(&body)).await;
        assert_eq!(status, 200, "{path}: {said}");
        serde_json::from_str::<Value>(&said).unwrap()
    };
    let said = call(
        "/remember",
        json!({"source": "notes", "body": "xqfirst", "for": "me"}),
    )
    .await;
    let them = said["source"]
        .as_str()
        .unwrap()
        .split(':')
        .nth(2)
        .unwrap()
        .to_string();
    let scope: Scope = Scope::org(
        said["scope"]
            .as_str()
            .unwrap()
            .strip_prefix("org:")
            .unwrap(),
    )
    .unwrap();
    let feed = Store::new(store.catalog());
    let began = feed.directory_loaded_after(None).await.unwrap().last_at;
    std::fs::write(&rows, "").unwrap();
    let held = tokio::spawn(memstore::log_org::since(
        Some(Begun::At(began)),
        async move {
            let alone = [Episode::new(
                "notes:1",
                b"xqheld",
                &[&format!("user:{them}")],
            )];
            feed.commit(&scope, "svc:feed", &alone, &[]).await
        },
    ));
    reached(&rows).await;
    call("/tenants/t_sent/users/u1/forget", json!({})).await;
    std::fs::remove_file(&rows).unwrap();
    let why = held.await.unwrap().unwrap_err().to_string();
    assert!(why.contains("nothing was saved"), "{why}");
    assert_eq!(files_with(pdir.path(), "xqheld"), Vec::<PathBuf>::new());
}

/// A person's forget is answered, and what they wrote is gone from storage, while another org's save that began before it
/// on the same server is still being committed. That save lands after.
#[tokio::test(flavor = "multi_thread")]
async fn a_forget_ends_while_another_orgs_save_is_still_being_committed() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let served = DemoteMidForget::on(store.catalog());
    let urls = servers(&store, &issuer, vec![served.clone()]).await;
    let s = urls[0].as_str();
    let bea = id_token(&issuer, "bea@acme.com");
    for org in ["acme", "other"] {
        let made = json!({"op": "create_org", "org": org, "admin": "alice@acme.com"});
        admin(s, made).await;
        let member =
            json!({"op": "add_member", "org": org, "user": "bea@acme.com", "role": "member"});
        admin(s, member).await;
    }
    let save = |org: &str, said: &str| {
        let (url, bea) = (format!("{s}/remember?org={org}"), bea.clone());
        let note = json!({"source": "notes", "body": said, "for": "team"});
        tokio::spawn(async move { post(&url, &bea, &note).await })
    };
    for org in ["acme", "other"] {
        let (status, said) = save(org, "xqgoes").await.unwrap();
        assert_eq!(status, 200, "{said}");
    }
    let of_acme = || {
        let mut files = files_with(dir.path(), "xqgoes");
        files.retain(|f| f.display().to_string().contains("memory_org_acme"));
        files
    };
    assert!(!of_acme().is_empty());

    let (reached, there) = tokio::sync::oneshot::channel();
    let (go_on, go) = tokio::sync::oneshot::channel();
    let ns = NamespaceIdent::new(memstore::SYSTEM_NS.into());
    let held = Held { ns, reached, go };
    *served.late.lock().unwrap() = Some((memstore::LEDGER, 1, held));
    let other = save("other", "xqstays");
    there.await.unwrap();
    let forget = json!({"op": "forget_user", "org": "acme", "user": "bea@acme.com"});
    tokio::time::timeout(Duration::from_secs(45), admin(s, forget))
        .await
        .expect("the forget waits for another org's save");
    assert_eq!(of_acme(), Vec::<PathBuf>::new());
    assert!(!other.is_finished(), "the save was not held");
    go_on.send(()).unwrap();
    let (status, said) = other.await.unwrap();
    assert_eq!(status, 200, "{said}");
}

/// A forget has every write under way on another server read the directory once between them. A directory that can't be
/// read lets none of them through: each fails, to be sent again, and leaves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn writes_under_way_read_the_directory_once_after_a_forget_or_are_not_saved() {
    use memstore::forgets::Begun;
    if !crate::own_process(
        "offboarding::writes_under_way_read_the_directory_once_after_a_forget_or_are_not_saved",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let hold = dir.path().join("hold");
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        // Nothing else reads the directory again.
        std::env::set_var("AMPUP_MEMORY_MAX_STALENESS_MS", "600000");
        let set = format!("pause_before_ledger={}", hold.display());
        std::env::set_var("AMPUP_MEMORY_TEST", set);
    };
    let store = crate::local_store(dir.path()).await;
    let op = memstore::people::directory::Actor {
        user: "op".into(),
        superuser: true,
        ..Default::default()
    };
    let change = async |req: Value| {
        memstore::people::directory::apply(&store, &op, &serde_json::from_value(req).unwrap())
            .await
            .unwrap()
    };
    change(json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"})).await;
    change(json!({"op": "create_org", "org": "other", "admin": "alice@acme.com"})).await;
    let (acme, other) = (Scope::org("acme").unwrap(), Scope::org("other").unwrap());
    store.ensure_scope(&acme).await.unwrap();
    store.ensure_scope(&other).await.unwrap();
    let held = Arc::new(DemoteMidForget {
        inner: store.catalog(),
        store: store.clone(),
        aside: Default::default(),
        before: Default::default(),
        fails: Default::default(),
        unheard: Default::default(),
        armed: Default::default(),
        rewrite: Default::default(),
        leaves: Default::default(),
        panics: Default::default(),
        compacts: Default::default(),
        holds: Default::default(),
        refuses: Default::default(),
        stalls: Default::default(),
        late: Default::default(),
        made: Default::default(),
        dropped: Default::default(),
        gone: Default::default(),
        absent: Default::default(),
        after: Default::default(),
        resends: Default::default(),
        waits: Default::default(),
        loses: Default::default(),
    });
    let there = Store::new(held.clone());
    let began = there.directory_loaded_after(None).await.unwrap().last_at;
    // Each load of its table from the catalog.
    *held.compacts.lock().unwrap() = Some(("directory", usize::MAX));
    let reads = || usize::MAX - held.compacts.lock().unwrap().unwrap().1;
    let write = |n: usize| {
        let (there, acme) = (there.clone(), acme.clone());
        tokio::spawn(memstore::log_org::since(
            Some(Begun::At(began)),
            async move {
                let note = Episode::new(
                    &format!("note:{n}"),
                    format!("xqnote{n}x").as_bytes(),
                    &["*"],
                );
                there.commit(&acme, "cal@acme.com", &[note], &[]).await
            },
        ))
    };
    memstore::offboard::forget_user(&store, &op, "bea@acme.com", Some("acme"))
        .await
        .unwrap();
    let was = reads();
    // One in their name that doesn't say when it began.
    let unsaid = Episode::new(
        "mcp:remember_memory:bea@acme.com:notes",
        b"xqunsaid",
        &["*"],
    );
    let why = Store::new(store.catalog())
        .commit(&acme, "test", &[unsaid], &[])
        .await;
    assert!(why.unwrap_err().to_string().contains("nothing was saved"));
    assert_eq!(files_with(dir.path(), "xqunsaid"), Vec::<PathBuf>::new());
    let asks = |n: usize| {
        let (there, acme) = (there.clone(), acme.clone());
        let who = memstore::Principal::new("cal@acme.com", &[]);
        tokio::spawn(memstore::log_org::since(
            Some(Begun::At(began)),
            async move {
                let row = json!({"question": format!("q{n}?"), "answer": "yes"});
                memstore::qa_log::log(&there, &acme, &who, &row).await
            },
        ))
    };
    // The first read of the directory waits until the others have come to need it too.
    let (said, reading) = tokio::sync::oneshot::channel();
    let (go, told) = tokio::sync::oneshot::channel();
    *held.waits.lock().unwrap() = Some(("directory", said, told));
    tokio::spawn(async move {
        reading.await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        go.send(()).unwrap();
    });
    // Most land together; each question is a commit of its own.
    let notes: Vec<_> = (0..80).map(write).collect();
    for w in (0..20).map(asks).collect::<Vec<_>>() {
        w.await.unwrap().unwrap();
    }
    for w in notes {
        w.await.unwrap().unwrap();
    }
    assert_eq!(reads() - was, 1);
    // This server knows of the forget by now: what counts is when the write began.
    let hers = |began: i64| {
        let (there, acme) = (there.clone(), acme.clone());
        memstore::log_org::since(Some(Begun::At(began)), async move {
            let note = Episode::new("note:hers", b"xqhers", &["*"]);
            there.commit(&acme, "bea@acme.com", &[note], &[]).await
        })
    };
    // With another's, in one append to the ledger: that one lands.
    std::fs::write(&hold, "").unwrap();
    let first = write(300);
    while !hold.with_extension("reached").exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (late, another) = (tokio::spawn(hers(began)), write(301));
    tokio::time::sleep(Duration::from_millis(500)).await;
    std::fs::remove_file(&hold).unwrap();
    let why = late.await.unwrap().unwrap_err().to_string();
    assert!(why.contains("nothing was saved"), "{why}");
    for w in [first, another] {
        w.await.unwrap().unwrap();
    }
    assert_eq!(files_with(dir.path(), "xqhers"), Vec::<PathBuf>::new());
    assert!(!files_with(dir.path(), "xqnote301x").is_empty());
    let now = there.directory_loaded_after(None).await.unwrap().last_at;
    hers(now).await.unwrap();
    memstore::offboard::forget_user(&store, &op, "dan@acme.com", Some("acme"))
        .await
        .unwrap();
    let files = dir.path().join("warehouse/memory_system/directory");
    let aside = files.with_extension("aside");
    std::fs::rename(&files, &aside).unwrap();
    let late: Vec<_> = (100..110).map(write).collect();
    // An org nobody was forgotten in needs no look at it.
    let note = Episode::new("note:other", b"xqother", &["*"]);
    there
        .commit(&other, "cal@acme.com", &[note], &[])
        .await
        .unwrap();
    for w in late {
        let why = w.await.unwrap().unwrap_err().to_string();
        assert!(why.contains("Send it again"), "{why}");
    }
    std::fs::rename(&aside, &files).unwrap();
    assert_eq!(
        files_with(dir.path(), "xqnote10"),
        files_with(dir.path(), "xqnote10x")
    );
    write(200).await.unwrap().unwrap();
}

/// Records that come with a check ([`memstore::Arrival::checked`]) are written only where it lets them, given the
/// scope's state as the ledger they land on has it: one forgotten on another server before their commit's turn, or in
/// the batch it was queued with, is not written, and one forgotten after that isn't listed, with no text of it left. The
/// others of its commit are written, at once or when sent again, as are the batch's other commits. A commit elsewhere
/// meanwhile, or a compacted ledger, only has the check asked again. Where the ledger moves every time, or the state
/// can't be read, what is checked isn't committed, and the rest is.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_checked_is_checked_on_the_ledger_it_lands_on() {
    let dir = tempfile::tempdir().unwrap();
    let plain = crate::local_store(dir.path()).await;
    let acme = Scope::org("acme").unwrap();
    for scope in [&Scope::Org, &acme] {
        plain.ensure_scope(scope).await.unwrap();
    }
    let ns = acme.namespace();
    let (episodes, ledger) = (
        (ns.as_str(), memstore::EPISODES),
        (memstore::SYSTEM_NS, memstore::LEDGER),
    );
    let held = DemoteMidForget::on(plain.catalog());
    let one = Arc::new(Store::new(held.clone()));
    let two = Arc::new(Store::new(plain.catalog()));
    let amy = "mcp:remember_memory:amy@acme.com:notes";
    let note = |said: &str| Episode::sourced(amy, said.as_bytes(), &["user:amy@acme.com"]);
    // Each record is refused once the note it is of is forgotten.
    let of = |said: &str| note(&said.to_uppercase());
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sends = async |said: &[&str]| -> anyhow::Result<Option<String>> {
        let records: Vec<Episode> = said.iter().map(|s| note(s)).collect();
        let pairs = said.iter().zip(&records);
        let pairs: Vec<(String, String)> = pairs
            .map(|(s, e)| (of(s).episode_id, e.episode_id.clone()))
            .collect();
        let asked = asked.clone();
        let check = memstore::Arrival::checked(move |vis, _| {
            asked.fetch_add(1, Ordering::SeqCst);
            let gone = pairs.iter().filter(|(of, _)| vis.is_forgotten(of));
            gone.map(|(_, e)| e.clone()).collect()
        });
        one.commit_arrived(&acme, "test", &records, &check).await
    };
    let times = || asked.swap(0, Ordering::SeqCst);
    let kept = async |said: &str| {
        let now = Store::new(plain.catalog());
        let all = now.current_episodes(&acme).await.unwrap();
        all.contains_key(&note(said).episode_id)
    };
    let text = |said: &str| files_with(dir.path(), said).len();
    let forget = |store: &Arc<Store>, said: &str| {
        let (store, acme, id) = (store.clone(), acme.clone(), of(said).episode_id);
        move || {
            let (store, acme, id) = (store.clone(), acme.clone(), id.clone());
            async move {
                let forgot = store.forget(&acme, "amy@acme.com", &id, |s| s == amy);
                assert!(forgot.await.unwrap());
            }
        }
    };
    let writes = {
        let (two, acme) = (two.clone(), acme.clone());
        move || {
            let (two, acme) = (two.clone(), acme.clone());
            async move {
                let said = uuid::Uuid::new_v4().to_string();
                let new = Episode::new("notes", said.as_bytes(), &["*"]);
                two.commit(&acme, "test", &[new], &[]).await.unwrap();
            }
        }
    };
    let compacts = |first: Option<&str>| {
        let (two, first) = (two.clone(), first.map(|s| forget(&two, s)));
        move || {
            let (two, first) = (two.clone(), first.as_ref().map(|f| f()));
            async move {
                if let Some(forgets) = first {
                    forgets.await;
                }
                let quiet = &memstore::offboard::quiet;
                let ledger = two.rewrite_in(None, memstore::LEDGER, true, None, quiet);
                ledger.await.unwrap();
            }
        }
    };
    // `also` beside a commit of `said`, in the batch after one that waits for both, with what `held` is given then.
    let batched = async |said: &[&str],
                         also: &(dyn Fn() -> futures::future::BoxFuture<'static, ()> + Sync),
                         then: &(dyn Fn() + Sync)| {
        let (queued, ready) = tokio::sync::oneshot::channel::<()>();
        let ready = Arc::new(std::sync::Mutex::new(Some(ready)));
        held.before(memstore::SYSTEM_NS, memstore::LEDGER, 1, move || {
            let ready = ready.lock().unwrap().take().unwrap();
            async move { ready.await.unwrap() }
        });
        let first = Episode::new("notes", uuid::Uuid::new_v4().as_bytes(), &["*"]);
        let first = [first];
        let wait = || tokio::time::sleep(Duration::from_secs(1));
        let (first, sent, (), ()) = tokio::join!(
            one.commit(&Scope::Org, "test", &first, &[]),
            async {
                wait().await;
                sends(said).await
            },
            async {
                wait().await;
                also().await
            },
            async {
                wait().await;
                wait().await;
                then();
                queued.send(()).unwrap();
            },
        );
        first.unwrap();
        sent
    };
    let note_of = |said: &'static str| {
        let (one, acme) = (one.clone(), acme.clone());
        move || -> futures::future::BoxFuture<'static, ()> {
            let (one, acme) = (one.clone(), acme.clone());
            Box::pin(async move {
                let new = Episode::new("notes", said.as_bytes(), &["*"]);
                one.commit(&acme, "test", &[new], &[]).await.unwrap();
            })
        }
    };
    let listed = async |said: &str| {
        let new = Episode::new("notes", said.as_bytes(), &["*"]);
        let now = Store::new(plain.catalog());
        let all = now.current_episodes(&acme).await.unwrap();
        all.contains_key(&new.episode_id)
    };
    let all = ["xqueued", "xrows", "xledger", "xinbatch", "xcompacted"].map(of);
    two.commit(&acme, "test", &all, &[]).await.unwrap();

    assert!(sends(&["xstays"]).await.unwrap().is_some());
    assert!(kept("xstays").await && times() == 1, "nothing moved");

    // Forgotten elsewhere before its turn.
    forget(&two, "xqueued")().await;
    assert!(sends(&["xqueued", "xstaysone"]).await.unwrap().is_some());
    assert!(!kept("xqueued").await && kept("xstaysone").await);
    assert_eq!((times(), text("xqueued"), text("xstaysone")), (1, 0, 1));

    // Forgotten elsewhere once it was checked: as its rows are written, and as its commit is listed.
    for ((space, table), gone, stays, beside) in [
        (episodes, "xrows", "xstaystwo", "xbesiderows"),
        (ledger, "xledger", "xstaysthree", "xbesideledger"),
    ] {
        let then = || held.before(space, table, 1, forget(&two, gone));
        let sent = batched(&[gone, stays], &note_of(beside), &then).await;
        assert!(sent.unwrap().is_none() && held.did(), "{gone}");
        assert!(!kept(gone).await && !kept(stays).await && listed(beside).await);
        assert_eq!((times(), text(gone)), (2, 1), "{gone}");
        // But where the same record was sent to another server too.
        two.commit(&acme, "test", &[note(stays)], &[])
            .await
            .unwrap();
        let both = [note(gone), note(stays)];
        one.drop_left_out(&acme, &[&both[0], &both[1]])
            .await
            .unwrap();
        assert_eq!((text(gone), text(stays)), (0, 1));
    }

    // Forgotten in the batch it was queued with.
    let forgets = forget(&one, "xinbatch");
    let forgets = || -> futures::future::BoxFuture<'static, ()> { Box::pin(forgets()) };
    let sent = batched(&["xinbatch"], &forgets, &|| ()).await;
    assert!(sent.unwrap().is_none() && !kept("xinbatch").await);
    assert_eq!(text("xinbatch"), 0);
    times();

    // The ledger moves once, with nothing forgotten, then is compacted, then compacted with a forget.
    held.before(ledger.0, ledger.1, 1, writes.clone());
    assert!(sends(&["xmoved"]).await.unwrap().is_some());
    assert!(held.did() && kept("xmoved").await && times() == 2);
    held.before(episodes.0, episodes.1, 1, compacts(None));
    assert!(sends(&["xrewritten"]).await.unwrap().is_some());
    assert!(held.did() && kept("xrewritten").await);
    held.before(episodes.0, episodes.1, 1, compacts(Some("xcompacted")));
    assert!(sends(&["xcompacted"]).await.unwrap().is_none());
    assert!(held.did() && !kept("xcompacted").await);

    // It moves every time, and what is checked is left for later.
    let then = || held.before(ledger.0, ledger.1, 6, writes.clone());
    let sent = batched(&["xbusy"], &note_of("xbesidebusy"), &then).await;
    let e = sent.unwrap_err();
    assert!(e.is::<memstore::NotChecked>() && held.did(), "{e:#}");
    assert!(!kept("xbusy").await && listed("xbesidebusy").await);
    // Nor is it written where the deletes can't be read.
    let deletes = NamespaceIdent::new(ns.clone());
    let deletes = TableIdent::new(deletes, memstore::RETRACTIONS.into());
    *held.fails.lock().unwrap() = Some(deletes);
    let e = sends(&["xunread"]).await.unwrap_err();
    *held.fails.lock().unwrap() = None;
    assert!(e.is::<memstore::NotChecked>(), "{e:#}");
    assert_eq!(text("xunread"), 0);
    // One that landed, its answer lost, keeps its text.
    let on = TableIdent::new(NamespaceIdent::new(ledger.0.into()), ledger.1.into());
    *held.unheard.lock().unwrap() = Some(on);
    sends(&["xlost"]).await.unwrap_err();
    assert!(kept("xlost").await, "the control");
    one.drop_left_out(&acme, &[&note("xlost")]).await.unwrap();
    assert_eq!(text("xlost"), 1);
    for said in ["xbusy", "xunread"] {
        assert!(sends(&[said]).await.unwrap().is_some());
        assert!(kept(said).await);
    }
}

/// A session ends on one server, and some of it is forgotten at once on another, whose answer log is from before the
/// end: the session stays listed. Its page shows every part of its conversation that is left, in order, those that landed
/// since too, and none that was forgotten or that has some of the same entries.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_forgotten_on_a_server_behind_stays_listed() {
    use crate::isolation::{ACME_KEY, ADMIN_KEY, platform_call, platform_servers};
    use reqwest::Method;
    if !crate::own_process("offboarding::a_session_forgotten_on_a_server_behind_stays_listed") {
        return;
    }
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        // What is held is written when this says so.
        std::env::set_var("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600");
    }
    let dir = tempfile::tempdir().unwrap();
    let (servers, store) = platform_servers(dir.path(), 2).await;
    let user = [("x-memstore-tenant", "t_behind"), ("x-memstore-user", "u1")];
    let ask = async |s: usize, path: &str, body: Value| -> Value {
        let s = servers[s].as_str();
        let (status, said) =
            platform_call(s, Method::POST, path, ACME_KEY, &user, Some(&body)).await;
        assert_eq!(status, 200, "{path}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    ask(0, "/sessions", json!({"task": "hello"})).await;
    let at = "/tenants/t_behind";
    let tenant = platform_call(&servers[0], Method::GET, at, ACME_KEY, &[], None).await;
    let org = serde_json::from_str::<Value>(&tenant.1).unwrap()["org"].clone();
    let scope = Scope::org(org.as_str().unwrap()).unwrap();
    let page = async |s: usize, id: &str| -> String {
        let q = json!({"op": "conversation", "org": org, "id": id, "full": true});
        post(&format!("{}/admin", servers[s]), ADMIN_KEY, &q)
            .await
            .1
    };
    let now = || Store::new(store.catalog());
    // More than once: a server may read its tables again at any time.
    for n in 0..5 {
        let v = ask(0, "/sessions", json!({"task": "draft the renewal"})).await;
        let id = v["session_id"].as_str().unwrap().to_string();
        for (from, said) in [
            (0, format!("xbehindfirst{n}")),
            (2, format!("xbehindgone{n}")),
            (4, format!("xbehindstays{n}")),
        ] {
            let part = json!({"session_id": id, "event": {"kind": "stop"}, "conversation_from": from,
                              "conversation_to": from + 2, "conversation_so_far": format!("User: {said}\n\nClaude: done")});
            ask(0, "/advice", part).await;
        }
        memstore::sessions::flush().await.unwrap();
        let of = format!("sessions/{id}/conversation/0000000002-0000000004");
        let all = now().current_episodes(&scope).await.unwrap();
        let part = all.values().find(|e| e.document.as_deref() == Some(&of));
        let gone = part.expect("a part").clone();
        // Read there a moment ago, so its next read is of what it holds.
        page(1, "none").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let end = json!({"session_id": id, "outcome": format!("sent xbehindgone{n}")});
        ask(0, "/sessions/end", end).await;
        memstore::sessions::flush().await.unwrap();
        ask(1, "/forget", json!({"episode_id": gone.episode_id})).await;
        // Parts that land after it: one with some of the entries forgotten, and one after them all.
        let acl: Vec<&str> = gone.acl.iter().map(String::as_str).collect();
        let late = [
            ("0000000003-0000000005", format!("User: xbehindgoneover{n}")),
            ("0000000006-0000000008", format!("User: xbehindlast{n}")),
        ]
        .map(|(part, said)| {
            Episode::sourced(&gone.source, said.as_bytes(), &acl)
                .version_of(&format!("sessions/{id}/conversation/{part}"))
        });
        now().commit(&scope, "test", &late, &[]).await.unwrap();

        // Its row is committed a moment after the forget answers.
        let up = Instant::now();
        let l = loop {
            let log = memstore::qa_log::list(&now(), &scope, None).await.unwrap();
            if let Some(l) = log.into_iter().find(|l| l.answer_id == id) {
                break l;
            }
            let waited = up.elapsed() < Duration::from_secs(15);
            assert!(waited, "{n}: the session is listed no more");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert!(l.session.as_ref().unwrap().ended_at.is_some(), "{n}: {l:?}");
        assert!(!format!("{l:?}").contains("xbehindgone"), "{n}: {l:?}");
        for s in [0, 1] {
            let up = Instant::now();
            loop {
                let said = page(s, &id).await;
                // What is left, in order.
                let at = ["first", "stays", "last"].map(|t| said.find(&format!("xbehind{t}{n}")));
                if at.iter().all(Option::is_some) && !said.contains("xbehindgone") {
                    assert!(at.is_sorted(), "{n} on {s}: {said}");
                    break;
                }
                assert!(up.elapsed() < Duration::from_secs(30), "{n} on {s}: {said}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// A forget of some of a session's conversation on one server, as the other commits a record of the session it had
/// checked: before the record is written, and again as its commit is listed. The record is not written, for a session
/// and for the copy another server opened of it, nor is one the sweep writes as it judges the session; no server shows
/// it; and what is said nothing of is written. Where the memory changes every time the records are checked, they are
/// written at the next flush, and the session is listed until then with nothing it said; another server may have
/// written one of its own by then, and a forget takes both. A forget takes a record written while it is made, or says
/// that it isn't finished. Nor is a record written of a conversation forgotten whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_checked_before_a_forget_is_not_written_after_it() {
    if !crate::own_process("offboarding::a_record_checked_before_a_forget_is_not_written_after_it")
    {
        return;
    }
    let url = crate::advice_versions::model(Default::default()).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_LLM", "openai"),
            ("AMPUP_MEMORY_LLM_URL", url.as_str()),
            ("AMPUP_MEMORY_LLM_KEY", "stand-in"),
            ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let judge = memstore::extract::Extractor::from_env().unwrap().unwrap();
    // SAFETY: as above.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_LLM", "off"),
            ("AMPUP_MEMORY_DECIDE", "off"),
            ("AMPUP_MEMORY_GRADE", "off"),
            ("AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS", "0"),
            ("AMPUP_MEMORY_SESSION_SWEEP_SECS", "36000"),
            // What is held is written when this says so.
            ("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600"),
            // This does work before the ledger's next updates, meant for those that list a record or a forget. It
            // writes about as many files there as a daytime compaction starts at, whose updates would take that work.
            ("AMPUP_MEMORY_COMPACT", "off"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let held = [
        DemoteMidForget::on(store.catalog()),
        DemoteMidForget::on(store.catalog()),
    ];
    let catalogs = held.iter().map(|h| h.clone() as Arc<dyn Catalog>).collect();
    let urls = servers(&store, &issuer, catalogs).await;
    let create = json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"});
    admin(&urls[0], create).await;
    let scope = Scope::org("acme").unwrap();
    let ns = scope.namespace();
    store.ensure_scope(&scope).await.unwrap();
    let alice = id_token(&issuer, "alice@acme.com");
    let ask = async |s: usize, path: &str, body: Value| -> Value {
        let (status, said) = post(&format!("{}{path}?org=acme", urls[s]), &alice, &body).await;
        assert_eq!(status, 200, "{path} {body}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    // Each server has read the new org.
    for url in &urls {
        let up = Instant::now();
        let none = json!({"episode_id": "none"});
        while post(&format!("{url}/forget?org=acme"), &alice, &none)
            .await
            .0
            == 403
        {
            assert!(up.elapsed() < Duration::from_secs(30), "no org acme");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let page = async |s: usize, id: &str| -> (u16, String) {
        let q = json!({"op": "conversation", "org": "acme", "id": id, "full": true});
        post(&format!("{}/admin", urls[s]), ADMIN_KEY, &q).await
    };
    let flush = async || memstore::sessions::flush().await.map(|_| ());
    let now = || Store::new(store.catalog());
    // The id and text of each record of a session that anyone may read.
    let records = async || -> Vec<(String, String)> {
        let all = now().current_episodes(&scope).await.unwrap();
        let vis = now().fresh_visibility(&scope, memstore::MAIN).await;
        let vis = vis.unwrap();
        // Not the parts of its conversation, whose source says so.
        let ids = all.values().filter(|e| {
            let of = e.source.split_once(":memstore:session:");
            of.is_some_and(|(_, id)| !id.contains(':')) && !vis.is_forgotten(&e.episode_id)
        });
        let ids: Vec<String> = ids.map(|e| e.episode_id.clone()).collect();
        let bodies = now().episode_bodies(&scope, ids).await.unwrap();
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        bodies
            .into_iter()
            .map(|(id, b)| (id, text(b.to_vec())))
            .collect()
    };
    let says = async |tag: &str| records().await.iter().any(|(_, t)| t.contains(tag));
    let row = async |id: &str| {
        let log = memstore::qa_log::list_ids(&now(), &scope, &[id]).await;
        log.unwrap().into_iter().next()
    };
    // A session on the first server, its conversation written: a part that stays, then one that says `xback<tag>`.
    let begun = async |tag: &str| -> String {
        let new = json!({"task": "draft the renewal", "context": "renewal"});
        let v = ask(0, "/sessions", new).await;
        let id = v["session_id"].as_str().unwrap().to_string();
        for (from, said) in [(0, format!("xstays{tag}")), (2, format!("xback{tag}"))] {
            let part = json!({"session_id": id, "event": {"kind": "stop"}, "conversation_from": from,
                              "conversation_to": from + 2, "conversation_so_far": format!("User: {said}")});
            ask(0, "/advice", part).await;
        }
        flush().await.unwrap();
        id
    };
    let part = async |id: &str, which: &str| -> String {
        let doc = format!("sessions/{id}/conversation/{which}");
        let all = now().current_episodes(&scope).await.unwrap();
        let of = all.values().find(|e| e.document.as_deref() == Some(&doc));
        of.unwrap_or_else(|| panic!("no {doc}")).episode_id.clone()
    };
    let last = "0000000002-0000000004";
    // A forget of episode `id` on server `s`.
    let forget = |s: usize, id: String| {
        let (at, alice) = (format!("{}/forget?org=acme", urls[s]), alice.clone());
        move || {
            let (at, alice, id) = (at.clone(), alice.clone(), id.clone());
            async move {
                let (status, said) = post(&at, &alice, &json!({"episode_id": id})).await;
                assert_eq!(status, 200, "{said}");
            }
        }
    };
    let ends = |id: &str, tag: &str| {
        json!({"session_id": id, "outcome": format!("sent xoutcome{tag}"),
               "transcript": format!("User: xstays{tag}\nUser: xback{tag}")})
    };
    // The files that hold the text of a record of session `id`, which begins with its id, or with its copy's.
    let stored = |id: &str| -> std::collections::BTreeSet<_> {
        let mut files = files_with(dir.path(), &format!("Session {id}\n"));
        files.extend(files_with(dir.path(), &format!("Session {id}.")));
        files.into_iter().collect()
    };
    let none = std::collections::BTreeSet::new();
    // No server shows any of `xback<tag>` in session `id`, once it reads what was committed by now.
    let hidden = async |id: &str, tag: &str| {
        assert!(!says(&format!("xback{tag}")).await, "{tag}: a record of it");
        for s in [0, 1] {
            let up = Instant::now();
            loop {
                let (_, said) = page(s, id).await;
                if !said.contains(&format!("xback{tag}")) {
                    break;
                }
                assert!(
                    up.elapsed() < Duration::from_secs(30),
                    "{tag} on {s}: {said}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };

    // How the id of a copy another server opens of her session ends.
    let alices = memstore::people::directory::user_id("alice@acme.com");
    let alices = sha2::Sha256::digest(alices.as_bytes());
    let alices: String = alices[..6].iter().map(|b| format!("{b:02x}")).collect();
    for (n, (table, copied)) in [
        (memstore::EPISODES, false),
        (memstore::LEDGER, false),
        (memstore::EPISODES, true),
        (memstore::LEDGER, true),
    ]
    .into_iter()
    .enumerate()
    {
        // The server that holds the record, and the one the forget goes to.
        let (at, other) = if copied { (1, 0) } else { (0, 1) };
        let near = begun(&format!("near{n}")).await;
        let mut tries = 0;
        let (tag, id) = loop {
            tries += 1;
            assert!(tries < 20, "no copy was opened");
            let tag = format!("{n}n{tries}");
            if copied {
                // Read there a moment ago, so its next read is of what it holds.
                page(1, "none").await;
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let id = begun(&tag).await;
            ask(at, "/sessions/end", ends(&id, &tag)).await;
            if !copied {
                break (tag, (id.clone(), id));
            }
            let copy = format!("{id}.{alices}");
            if page(1, &copy).await.0 == 200 {
                break (tag, (id, copy));
            }
            flush().await.unwrap();
        };
        let (id, shown) = id;
        ask(at, "/sessions/end", ends(&near, &format!("near{n}"))).await;
        let space = if table == memstore::LEDGER {
            memstore::SYSTEM_NS
        } else {
            &ns
        };
        held[at].before(space, table, 1, forget(other, part(&id, last).await));
        flush().await.unwrap();
        assert!(held[at].did(), "{table}: nothing was forgotten meanwhile");
        flush().await.unwrap();
        assert!(says(&format!("xbacknear{n}")).await, "the control");
        hidden(&shown, &tag).await;
        hidden(&id, &tag).await;
        // Its row says nothing its record did.
        let l = row(&shown).await.expect("listed");
        assert!(l.episodes.is_empty() && l.answer.is_none(), "{l:?}");
        if !copied {
            let l = row(&near).await.expect("the control");
            assert!(l.episodes.len() == 1 && l.answer.is_some(), "{l:?}");
        }
        assert_eq!(stored(&id), none, "{tag}");
        assert_eq!(stored(&shown), none, "{tag}");
        assert_ne!(stored(&near), none, "the control");
    }

    // Her whole conversation forgotten on the other server as the record of its end is written, the first of it kept.
    for (n, table) in [memstore::EPISODES, memstore::LEDGER]
        .into_iter()
        .enumerate()
    {
        let space = if table == memstore::LEDGER {
            memstore::SYSTEM_NS
        } else {
            &ns
        };
        let mut ids = vec![];
        for which in ["whole", "other"] {
            let thread = format!("{which}{n}");
            let new = json!({"task": "draft the renewal", "context": "renewal",
                             "harness": "claude-code", "thread": thread, "repo": "shop"});
            let v = ask(0, "/sessions", new).await;
            let id = v["session_id"].as_str().unwrap().to_string();
            ask(0, "/sessions/end", ends(&id, &thread)).await;
            ids.push(id);
        }
        let (at, alice) = (format!("{}/turns/forget?org=acme", urls[1]), alice.clone());
        held[0].before(space, table, 1, move || {
            let (at, alice) = (at.clone(), alice.clone());
            async move {
                let of = json!({"app": "claude-code", "session_id": format!("whole{n}")});
                let (status, said) = post(&at, &alice, &of).await;
                assert_eq!(status, 200, "{said}");
            }
        });
        flush().await.unwrap();
        assert!(held[0].did(), "{table}: nothing was forgotten meanwhile");
        flush().await.unwrap();
        assert!(says(&format!("xbackother{n}")).await, "the control");
        assert!(!says(&format!("xbackwhole{n}")).await, "{table}");
        assert_eq!(stored(&ids[0]), none, "{table}");
        assert_ne!(stored(&ids[1]), none, "the control");
    }

    // A session that ended and has no record: its end's was forgotten once written, with a part of it.
    let recordless = async |tag: &str| -> String {
        let id = begun(tag).await;
        let more = json!({"session_id": id, "event": {"kind": "stop"}, "conversation_from": 4,
                          "conversation_to": 6, "conversation_so_far": "User: xgone"});
        ask(0, "/advice", more).await;
        ask(
            0,
            "/sessions/end",
            json!({"session_id": id, "outcome": "sent"}),
        )
        .await;
        flush().await.unwrap();
        forget(0, part(&id, "0000000004-0000000006").await)().await;
        flush().await.unwrap();
        assert!(row(&id).await.unwrap().episodes.is_empty());
        id
    };
    // The record the sweep writes of one, some of it forgotten as it is judged.
    let id = recordless("judged").await;
    let back = part(&id, last).await;
    // Its end's record, forgotten once written.
    let before = stored(&id);
    held[0].before(&ns, memstore::EPISODES, 1, forget(1, back));
    let sweeps = async |by: Store| {
        let hour = Duration::from_secs(3600);
        let signed = |a: &str| format!("mcp:remember_memory:{a}:");
        let swept = memstore::sessions::sweep(&by, &scope, Some(&judge), true, hour, signed);
        swept.await.unwrap();
    };
    let swept = async || {
        sweeps(Store::new(held[0].clone())).await;
        flush().await.unwrap();
    };
    swept().await;
    assert!(held[0].did(), "the sweep wrote no record");
    hidden(&id, "judged").await;
    assert_eq!(stored(&id), before);
    swept().await;
    assert!(
        says("xstaysjudged").await,
        "judged again, from what is left"
    );
    hidden(&id, "judged").await;
    // And one whose record's source is deleted as it is judged, by a server whose clock is behind. A server whose clock
    // is ahead made a commit on another branch before that.
    let id = recordless("sourced").await;
    let before = stored(&id);
    let behind = now().with_clock_offset(Duration::from_secs(5), false);
    let ahead = now().with_clock_offset(Duration::from_secs(3600), true);
    ahead
        .create_branch(&scope, "proposal", "test")
        .await
        .unwrap();
    let source = format!("mcp:remember_memory:alice@acme.com:memstore:session:{id}");
    held[0].before(&ns, memstore::EPISODES, 1, {
        let (scope, target) = (scope.clone(), AclTarget::Source(source));
        move || {
            let (behind, scope, target) = (behind.clone(), scope.clone(), target.clone());
            async move {
                let gone = behind.retract_episodes(&scope, "test", &target).await;
                gone.unwrap();
            }
        }
    });
    swept().await;
    assert!(held[0].did(), "the sweep wrote no record");
    assert!(!says("xstayssourced").await, "written after its delete");
    assert_eq!(stored(&id), before);
    // Its session goes with the record it was given.
    assert!(row(&id).await.is_none(), "listed without its record");
    swept().await;
    assert!(!says("xstayssourced").await, "written at the next sweep");
    assert!(row(&id).await.is_none(), "listed again by the next sweep");

    // The other order: a record another server checked and wrote once a forget had looked for what it takes, and before
    // it was made. A forget that can't look again for what was written meanwhile isn't finished, and made again is.
    let table = |ns: &str, t: &str| TableIdent::new(NamespaceIdent::new(ns.into()), t.into());
    for (tag, fails) in [("late", false), ("latefails", true)] {
        let id = begun(tag).await;
        ask(0, "/sessions/end", ends(&id, tag)).await;
        assert!(!says(&format!("xback{tag}")).await);
        held[1].before(&ns, memstore::EPISODES, 1, || async {
            memstore::sessions::flush().await.unwrap();
        });
        let back = part(&id, last).await;
        let again = forget(1, back.clone());
        if fails {
            let (on, episodes) = (Arc::downgrade(&held[1]), table(&ns, memstore::EPISODES));
            let flushes = held[1].before.lock().unwrap().take().unwrap().work;
            let scope = scope.clone();
            held[1].before(&ns, memstore::EPISODES, 1, move || {
                let (on, episodes, flushed) = (on.clone(), episodes.clone(), flushes());
                let scope = scope.clone();
                async move {
                    flushed.await;
                    // From the commit on.
                    on.upgrade().unwrap().once_listed(&scope, move |h| {
                        *h.fails.lock().unwrap() = Some(episodes.clone());
                    });
                }
            });
            let at = format!("{}/forget?org=acme", urls[1]);
            let (status, said) = post(&at, &alice, &json!({"episode_id": back})).await;
            *held[1].fails.lock().unwrap() = None;
            assert!(status != 200 && said.contains("Forget it again"), "{said}");
            assert!(says(&format!("xback{tag}")).await, "the control");
        }
        again().await;
        assert!(held[1].did(), "{tag}: nothing was written meanwhile");
        flush().await.unwrap();
        hidden(&id, tag).await;
        let l = row(&id).await.expect("listed");
        assert!(l.episodes.is_empty() && l.answer.is_none(), "{l:?}");
    }

    // The memory changes each time the records are checked: another person's note, every time.
    let id = begun("busy").await;
    ask(0, "/sessions/end", ends(&id, "busy")).await;
    let catalog = store.catalog();
    let kept_back = memstore::metrics::RECORDS_KEPT_BACK.get();
    let changes = move || {
        let other = Store::new(catalog.clone());
        async move {
            let said = uuid::Uuid::new_v4().to_string();
            let note = Episode::new("notes", said.as_bytes(), &["*"]);
            let scope = Scope::org("acme").unwrap();
            other.commit(&scope, "test", &[note], &[]).await.unwrap();
        }
    };
    held[0].before(memstore::SYSTEM_NS, memstore::LEDGER, 6, changes.clone());
    flush().await.unwrap();
    assert!(held[0].did() && !says("xbackbusy").await);
    assert_eq!(memstore::metrics::RECORDS_KEPT_BACK.get(), kept_back + 1);
    let l = row(&id).await.expect("listed");
    let said = format!("{l:?}");
    assert!(l.session.as_ref().unwrap().ended_at.is_some(), "{said}");
    assert!(
        l.question.is_empty() && l.episodes.is_empty() && !said.contains("xoutcomebusy"),
        "{said}"
    );
    // The other server judges it by then, and writes a record of its own: a forget takes both.
    sweeps(Store::new(store.catalog())).await;
    // Its row lands while this one's record is held still.
    held[0].before(memstore::SYSTEM_NS, memstore::LEDGER, 6, changes);
    flush().await.unwrap();
    assert!(held[0].did());
    let theirs = async || {
        let all = records().await.into_iter();
        all.filter(|(_, t)| t.contains("xbackbusy")).count()
    };
    assert_eq!(theirs().await, 1, "the other server's");
    memstore::sessions::flush_last().await.unwrap();
    assert_eq!(theirs().await, 2, "written at the next flush");
    let said = format!("{:?}", row(&id).await);
    assert!(
        said.contains("xoutcomebusy") && said.contains("\"renewal\""),
        "{said}"
    );
    forget(1, part(&id, last).await)().await;
    hidden(&id, "busy").await;
    assert_eq!(theirs().await, 0);

    // A server that stops while its records can't be checked goes on until they can, and writes them then.
    let id = begun("stops").await;
    ask(0, "/sessions/end", ends(&id, "stops")).await;
    let kept_back = memstore::metrics::RECORDS_KEPT_BACK.get();
    *held[0].fails.lock().unwrap() = Some(TableIdent::new(
        NamespaceIdent::new(ns.clone()),
        memstore::RETRACTIONS.into(),
    ));
    let checks_again = async {
        // The first flush writes the session's row, and the next has nothing else to write.
        while memstore::metrics::RECORDS_KEPT_BACK.get() < kept_back + 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!says("xbackstops").await, "written unchecked");
        *held[0].fails.lock().unwrap() = None;
    };
    let within = Duration::from_secs(60);
    let stops = async { tokio::join!(memstore::sessions::flush_last(), checks_again) };
    let (wrote, ()) = tokio::time::timeout(within, stops)
        .await
        .expect("it goes on");
    wrote.unwrap();
    assert!(says("xbackstops").await);
    assert_eq!(memstore::sessions::records_held(), 0);
}

/// Part of a session's conversation forgotten: once the forget is answered, and whatever is written later, the
/// session's row says nothing of its ask, name, outcome or reason from before, whether the session is open, ended with
/// no record kept, or held by another server with a step or its end. What came after stays: that it ended, and an
/// outcome given since. A forget whose row can't be written says it isn't finished, and one that can't tell whether it was
/// made says that; made again, or by the server later, each is finished.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_part_leaves_its_sessions_row_too() {
    if !crate::own_process("offboarding::a_forgotten_part_leaves_its_sessions_row_too") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("hold")).unwrap();
    let hold = format!("train_log_hold={}", dir.path().join("hold").display());
    let url = crate::advice_versions::model(Default::default()).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_LLM", "openai"),
            ("AMPUP_MEMORY_LLM_URL", url.as_str()),
            ("AMPUP_MEMORY_LLM_KEY", "stand-in"),
            ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let judge = memstore::extract::Extractor::from_env().unwrap().unwrap();
    // SAFETY: as above.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_TEST", hold.as_str()),
            ("AMPUP_MEMORY_DECIDE", "off"),
            ("AMPUP_MEMORY_GRADE", "off"),
            ("AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS", "0"),
            ("AMPUP_MEMORY_SESSION_SWEEP_SECS", "36000"),
            // What is held is written when this says so.
            ("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let held = [
        DemoteMidForget::on(store.catalog()),
        DemoteMidForget::on(store.catalog()),
    ];
    let catalogs = held.iter().map(|h| h.clone() as Arc<dyn Catalog>).collect();
    let urls = servers(&store, &issuer, catalogs).await;
    let create = json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"});
    admin(&urls[0], create).await;
    let scope = Scope::org("acme").unwrap();
    let ns = scope.namespace();
    store.ensure_scope(&scope).await.unwrap();
    let alice = id_token(&issuer, "alice@acme.com");
    let sent = async |s: usize, path: &str, body: Value| -> (u16, String) {
        // As the hook client, whose names alone are taken.
        let to = CLIENT.post(format!("{}{path}?org=acme", urls[s]));
        let to = to.header("user-agent", "memstore-hook/0.1.76");
        let r = to.bearer_auth(&alice).body(body.to_string()).send().await;
        let r = r.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    };
    let ask = async |s: usize, path: &str, body: Value| -> Value {
        let (status, said) = sent(s, path, body).await;
        assert_eq!(status, 200, "{path}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    // Each server has read the new org.
    for s in [0, 1] {
        let up = Instant::now();
        while sent(s, "/forget", json!({"episode_id": "none"})).await.0 == 403 {
            assert!(up.elapsed() < Duration::from_secs(30), "no org acme");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let flush = async || memstore::sessions::flush().await.unwrap();
    let now = || Store::new(store.catalog());
    let row = async |id: &str| {
        let log = memstore::qa_log::list_ids(&now(), &scope, &[id]).await;
        log.unwrap().into_iter().next().expect("listed")
    };
    let step = async |s: usize, id: &str, tag: &str, from: u64, said: &str| {
        let part = json!({"session_id": id, "event": {"kind": "stop"}, "name": format!("xname{tag}"),
                          "conversation_from": from, "conversation_to": from + 2,
                          "conversation_so_far": format!("User: {said}"),
                          "usage": {"models": {"m": {"calls": from + 1, "input": 1}}}});
        ask(s, "/advice", part).await;
    };
    // A session on server `s`, its conversation and row written: its ask, then more.
    let begun = async |s: usize, tag: &str| -> String {
        let task = format!("xask{tag} renewal");
        let v = ask(s, "/sessions", json!({"task": task, "context": task})).await;
        let id = v["session_id"].as_str().unwrap().to_string();
        step(s, &id, tag, 0, &task).await;
        step(s, &id, tag, 2, "and the rest").await;
        flush().await;
        id
    };
    let part = async |id: &str| -> Value {
        let doc = format!("sessions/{id}/conversation/0000000000-0000000002");
        let all = now().current_episodes(&scope).await.unwrap();
        let of = all.values().find(|e| e.document.as_deref() == Some(&doc));
        json!({"episode_id": of.expect("a part").episode_id})
    };
    let ends = |id: &str, tag: &str| json!({"session_id": id, "outcome": format!("xout{tag}")});
    // Nothing of what `tag`'s session said before: its ended state and its outcome, if it has one.
    let without = async |id: &str, tag: &str| {
        let l = row(id).await;
        let said = format!("{l:?}");
        for word in ["xask", "xname"] {
            assert!(!said.contains(&format!("{word}{tag}")), "{tag}: {said}");
        }
        assert!(l.question.is_empty(), "{tag}: {said}");
        let s = l.session.as_ref().unwrap();
        assert!(!s.replaces.is_empty(), "{tag}: {said}");
        (
            s.ended_at.is_some(),
            l.answer.as_ref().map(|a| a.to_string()),
        )
    };

    // An open one, that goes on and ends: nothing gives it back its ask or its name.
    let id = begun(0, "open").await;
    let said = format!("{:?}", row(&id).await);
    assert!(
        said.contains("xaskopen") && said.contains("xnameopen"),
        "{said}"
    );
    ask(0, "/forget", part(&id).await).await;
    assert_eq!(without(&id, "open").await, (false, None));
    step(0, &id, "open", 4, "go on").await;
    let asked = json!({"session_id": id, "question": "what is the renewal price"});
    ask(0, "/advice", asked).await;
    flush().await;
    assert_eq!(without(&id, "open").await, (false, None));
    let mut end = ends(&id, "open");
    end["task"] = json!("xaskopen renewal");
    end["name"] = json!("xnameopen");
    ask(0, "/sessions/end", end).await;
    flush().await;
    let since = (true, Some("xoutopen".to_string()));
    assert_eq!(without(&id, "open").await, since);
    // One that ended with no record, its org taking no more as that was written: on the first try, and where its row
    // can't be written at first, before anything of it is or once it is held.
    let most = async |most: Value| {
        let full = !most.is_null();
        admin(
            &urls[0],
            json!({"op": "set_limits", "org": "acme", "max_episodes": most}),
        )
        .await;
        let up = Instant::now();
        let note = || Episode::new("note:full", uuid::Uuid::new_v4().as_bytes(), &["*"]);
        while now().commit(&scope, "test", &[note()], &[]).await.is_err() != full {
            assert!(up.elapsed() < Duration::from_secs(30), "limits not read");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let tags = ["bare", "unread", "unwritten"];
    let mut ids = vec![];
    for tag in tags {
        ids.push(begun(0, tag).await);
    }
    for (tag, id) in tags.into_iter().zip(&ids) {
        ask(0, "/sessions/end", ends(id, tag)).await;
    }
    most(json!(1)).await;
    flush().await;
    most(Value::Null).await;
    let table = |ns: &str, t: &str| TableIdent::new(NamespaceIdent::new(ns.into()), t.into());
    // The row the next forget writes isn't listed: the ledger isn't read from its write on.
    let row_not_listed = || {
        let (fail, on) = (Arc::downgrade(&held[0]), ns.clone());
        held[0].once_forgotten(&scope, move |h| {
            let fail = fail.clone();
            h.before(&on, memstore::QA_LOG, 1, move || {
                let of = table(memstore::SYSTEM_NS, memstore::LEDGER);
                *fail.upgrade().unwrap().fails.lock().unwrap() = Some(of);
                async {}
            });
        });
    };
    for (tag, id) in tags.into_iter().zip(&ids) {
        let l = row(id).await;
        let said = format!("{l:?}");
        assert!(
            l.episodes.is_empty() && said.contains(&format!("xout{tag}")),
            "{said}"
        );
        let part = part(id).await;
        if tag != "bare" {
            // Its log not read from the forget's commit on, or its row's commit not listed.
            match tag {
                "unread" => {
                    let of = table(&ns, memstore::QA_LOG);
                    let fail = move |h: &DemoteMidForget| {
                        *h.fails.lock().unwrap() = Some(of.clone());
                    };
                    held[0].once_forgotten(&scope, fail);
                }
                _ => row_not_listed(),
            }
            // The tool says so as its error.
            let tool = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": {"name": "forget_memory", "arguments": part}});
            let (unfinished, said) = match tag {
                "unread" => sent(0, "/forget", part.clone()).await,
                _ => sent(0, "/mcp", tool).await,
            };
            *held[0].fails.lock().unwrap() = None;
            assert!(held[0].did(), "{tag}");
            let failed = match tag {
                "unread" => unfinished == 503,
                _ => said.contains("\"isError\":true"),
            };
            assert!(failed && said.contains("Forget it again"), "{tag}: {said}");
            let said = format!("{:?}", row(id).await);
            assert!(said.contains(&format!("xout{tag}")), "the control: {said}");
        }
        ask(0, "/forget", part).await;
        assert_eq!(without(id, tag).await, (true, None));
        flush().await;
        assert_eq!(without(id, tag).await, (true, None));
    }
    // Nor does the sweep give one its ask, that judges it from what is left.
    let hour = Duration::from_secs(3600);
    let signed = |a: &str| format!("mcp:remember_memory:{a}:");
    let by = now();
    let swept = memstore::sessions::sweep(&by, &scope, Some(&judge), true, hour, signed);
    swept.await.unwrap();
    flush().await;
    let l = row(&ids[0]).await;
    assert!(!l.episodes.is_empty(), "not judged: {l:?}");
    assert!(without(&ids[0], "bare").await.0);

    // Held by the other server, a step or its end from before the forget: written before that server has seen the
    // forget, once it has, or as it is taken. Or ended there after the forget, the outcome given since.
    for (tag, end, when) in [
        ("step", false, "unseen"),
        ("end", true, "unseen"),
        ("stepseen", false, "seen"),
        ("endseen", true, "seen"),
        ("stepmeanwhile", false, "meanwhile"),
        ("endmeanwhile", true, "meanwhile"),
        ("endafter", true, "ended after"),
    ] {
        let id = begun(1, tag).await;
        let part = part(&id).await;
        if when == "ended after" {
            ask(0, "/forget", part.clone()).await;
        }
        match end {
            true => _ = ask(1, "/sessions/end", ends(&id, tag)).await,
            false => step(1, &id, tag, 4, "one more").await,
        }
        match when {
            "meanwhile" => {
                let (at, alice) = (format!("{}/forget?org=acme", urls[0]), alice.clone());
                let part = part.clone();
                held[1].before(&ns, memstore::QA_LOG, 1, move || {
                    let (at, alice, part) = (at.clone(), alice.clone(), part.clone());
                    async move {
                        let (status, said) = post(&at, &alice, &part).await;
                        assert_eq!(status, 200, "{said}");
                    }
                });
            }
            "ended after" => {}
            _ => _ = ask(0, "/forget", part.clone()).await,
        }
        if when == "seen" {
            let up = Instant::now();
            let of = json!({"data": [[0, part["episode_id"]]]});
            let ask = format!("xask{tag}");
            while sent(1, "/episode", of.clone()).await.1.contains(&ask) {
                assert!(up.elapsed() < Duration::from_secs(30), "not seen");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        flush().await;
        assert!(held[1].did(), "{tag}: nothing was forgotten meanwhile");
        let since = (when == "ended after").then(|| format!("xout{tag}"));
        assert_eq!(without(&id, tag).await, (end, since.clone()), "{tag}");
        flush().await;
        assert_eq!(without(&id, tag).await, (end, since), "{tag}");
        // What the step says its session used so far, as well.
        let said = format!("{:?}", row(&id).await.session.as_ref().unwrap().usage);
        assert!(end || said.contains("calls: 5"), "{tag}: {said}");
    }

    // Ended on a server that hasn't read of it, which opens a copy: before the forget, or after it.
    let alices = memstore::people::directory::user_id("alice@acme.com");
    let alices = sha2::Sha256::digest(alices.as_bytes());
    let alices: String = alices[..6].iter().map(|b| format!("{b:02x}")).collect();
    for (what, after) in [("copyended", false), ("copyendedafter", true)] {
        let mut tries = 0;
        loop {
            tries += 1;
            assert!(tries < 20, "no copy was opened");
            let tag = format!("{what}n{tries}x");
            // Read there a moment ago, so its next read is of what it holds.
            let q = json!({"op": "conversation", "org": "acme", "id": "none", "full": true});
            post(&format!("{}/admin", urls[1]), ADMIN_KEY, &q).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            let id = begun(0, &tag).await;
            let part = part(&id).await;
            let mut end = ends(&id, &tag);
            end["task"] = json!(format!("xask{tag} renewal"));
            if after {
                ask(0, "/forget", part.clone()).await;
            }
            ask(1, "/sessions/end", end).await;
            flush().await;
            let copy = format!("{id}.{alices}");
            let rows = async || {
                let log = memstore::qa_log::list_ids(&now(), &scope, &[&id, &copy]).await;
                log.unwrap()
            };
            let opened = rows().await.iter().any(|l| l.answer_id == copy);
            if !after {
                ask(0, "/forget", part).await;
            }
            let left = rows().await;
            for l in &left {
                let said = format!("{l:?}");
                assert!(!said.contains(&format!("xask{tag}")), "{said}");
                assert!(!said.contains(&format!("xname{tag}")), "{said}");
                assert!(after || !said.contains(&format!("xout{tag}")), "{said}");
            }
            if opened {
                // Both stay listed.
                assert_eq!(left.len(), 2, "{tag}: {left:?}");
                break;
            }
        }
    }

    // A step routed since before the forget puts nothing back: on the row the forget wrote, or the one it left held.
    let hold = dir.path().join("hold");
    for (tag, finished) in [("routed", true), ("routedheld", false)] {
        let id = begun(0, tag).await;
        if !finished {
            // Past the early write of its opening, 2 s after it: the next write of a row is the forget's.
            tokio::time::sleep(Duration::from_secs(3)).await;
            flush().await;
        }
        let part = part(&id).await;
        std::fs::write(hold.join("advising"), "").unwrap();
        let question = format!("xask{tag} renewal, how long");
        let asked = json!({"session_id": id, "question": question});
        let lands = async {
            let up = Instant::now();
            while !hold.join("advising.at").exists() {
                assert!(up.elapsed() < Duration::from_secs(30), "not routed");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if !finished {
                row_not_listed();
            }
            let (status, said) = sent(0, "/forget", part.clone()).await;
            *held[0].fails.lock().unwrap() = None;
            assert!(held[0].did(), "{tag}");
            let unfinished = status == 503 && said.contains("is forgotten, but");
            assert_eq!((status == 200, unfinished), (finished, !finished), "{said}");
            std::fs::remove_file(hold.join("advising")).unwrap();
        };
        tokio::join!(ask(0, "/advice", asked), lands);
        std::fs::remove_file(hold.join("advising.at")).unwrap();
        flush().await;
        assert_eq!(without(&id, tag).await, (false, None));
        ask(0, "/forget", part).await;
        assert_eq!(without(&id, tag).await, (false, None));
    }

    // One whose commit lands and is answered, and after which the ledger, that its server reads again for another request
    // meanwhile, can't be read: it says that it is made and not finished, and made again is finished.
    let id = begun(0, "thenunread").await;
    let named = part(&id).await;
    let (at, by) = (format!("{}/forget?org=acme", urls[0]), alice.clone());
    held[0].once_forgotten(&scope, move |h| {
        *h.fails.lock().unwrap() = Some(table(memstore::SYSTEM_NS, memstore::LEDGER));
        let none = json!({"episode_id": "none"});
        let other = post(&at, &by, &none);
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(other));
    });
    let (status, said) = sent(0, "/forget", named.clone()).await;
    *held[0].fails.lock().unwrap() = None;
    assert!(held[0].did(), "not listed");
    let words = "some of this is forgotten, but not all of it yet. Forget it again";
    assert!(status == 503 && said.contains(words), "{status}: {said}");
    ask(0, "/forget", named).await;
    assert_eq!(without(&id, "thenunread").await, (false, None));

    // A forget whose commit lands with its answer lost: made, as the ledger says, and finished. Where that can't be read
    // either, it says so, and made again is finished. A whole conversation's as a part's.
    for (tag, read) in [("lost", true), ("lostunread", false)] {
        let id = begun(0, tag).await;
        let whole = json!({"app": "claude-code", "session_id": format!("whole-{tag}")});
        // A note, and what this server serves of it, its kept answers among them.
        let word = format!("xnote{tag}");
        let note = remember(&urls[0], "?org=acme", &alice, &format!("{word} renewal")).await;
        extract(&store, &scope, &word, &[&note]).await;
        let served = async || {
            let read = reads(&urls[0], "?org=acme", &alice, &[&note])
                .await
                .unwrap();
            let facts = fact_reads(&urls[0], "?org=acme", &alice, &word).await;
            [read, json!(facts).to_string()].map(|t| t.contains(&word))
        };
        let up = Instant::now();
        while served().await != [true; 2] {
            assert!(
                up.elapsed() < Duration::from_secs(30),
                "{tag}: {:?}",
                served().await
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let note = json!({"episode_id": note});
        let mut home = 0;
        for (path, what) in [
            ("/forget", part(&id).await),
            ("/turns/forget", whole),
            ("/forget", note),
        ] {
            home = kept_home(&urls[0], "?org=acme", &alice, "/counts/sources").await;
            held[0].once_forgotten(&scope, move |h| {
                let ledger = table(memstore::SYSTEM_NS, memstore::LEDGER);
                *h.unheard.lock().unwrap() = Some(ledger.clone());
                *h.fails.lock().unwrap() = (!read).then_some(ledger);
            });
            let (status, said) = sent(0, path, what.clone()).await;
            *held[0].fails.lock().unwrap() = None;
            assert!(held[0].did() && held[0].unheard.lock().unwrap().is_none());
            assert_eq!(status, if read { 200 } else { 503 }, "{path}: {said}");
            let words = "isn't known whether this was forgotten. Forget it again";
            assert!(read || said.contains(words), "{path}: {said}");
            if !read {
                ask(0, path, what).await;
            }
        }
        let now = home_of(&urls[0], "?org=acme", &alice).await.unwrap();
        let sources = now.pointer("/counts/sources").and_then(Value::as_u64);
        assert!(sources.is_none_or(|n| n < home), "{tag}: {home}: {now}");
        assert_eq!(served().await, [false; 2], "{tag}: served once forgotten");
        assert_eq!(without(&id, tag).await, (false, None));
    }

    // Not made again, it is finished by the server: where it was committed since the time given. A step the other server
    // holds from before, or writes meanwhile, stays, with nothing of what was forgotten. So is one of a session that ended.
    let finish = async |of: Arc<dyn Catalog>, since: i64| {
        let store = Store::new(of);
        let done = memstore::sessions::finish_forgets(&store, &scope, false, since).await;
        let done = done.unwrap();
        assert!(done.failed.is_none() && done.left == 0, "{:?}", done.failed);
        done.sessions
    };
    // No one reads it: its forget landed.
    let no_one = [memstore::FORGOTTEN.to_string()];
    let is_hidden = async |of: &Value, tag: &str| {
        let all = now().current_episodes(&scope).await.unwrap();
        assert!(held[0].did(), "{tag}: not listed");
        let of = of["episode_id"].as_str().unwrap();
        assert_eq!(all[of].acl, no_one, "{tag}: not forgotten");
    };
    for (tag, meanwhile) in [
        ("left", None),
        ("leftended", None),
        ("leftstep", Some(false)),
        ("leftmeanwhile", Some(true)),
    ] {
        let id = begun(1, tag).await;
        let ended = tag == "leftended";
        if ended {
            ask(1, "/sessions/end", ends(&id, tag)).await;
            flush().await;
        }
        held[0].once_forgotten(&scope, move |h| {
            let ledger = table(memstore::SYSTEM_NS, memstore::LEDGER);
            *h.unheard.lock().unwrap() = Some(ledger.clone());
            *h.fails.lock().unwrap() = Some(ledger);
        });
        let part = part(&id).await;
        let (status, said) = sent(0, "/forget", part.clone()).await;
        *held[0].fails.lock().unwrap() = None;
        assert_eq!(status, 503, "{said}");
        is_hidden(&part, tag).await;
        // One whose record went with it isn't listed, but its row is there.
        let log = async || {
            memstore::qa_log::list_ids(&now(), &scope, &[&id])
                .await
                .unwrap()
        };
        let whole = format!("{:?}", log().await);
        assert!(ended || whole.contains(&format!("xask{tag}")), "{whole}");
        assert_eq!(finish(store.catalog(), i64::MAX).await, 0, "{tag}");
        assert_eq!(format!("{:?}", log().await), whole, "{tag}: changed");
        if meanwhile.is_some() {
            step(1, &id, tag, 4, "one more").await;
        }
        if meanwhile == Some(true) {
            held[0].before(&ns, memstore::QA_LOG, 1, || async {
                memstore::sessions::flush().await.unwrap();
            });
        }
        assert_eq!(finish(held[0].clone(), 0).await, 1, "{tag}");
        assert!(held[0].did(), "{tag}: nothing was written meanwhile");
        assert_eq!(without(&id, tag).await, (ended, None));
        flush().await;
        assert_eq!(without(&id, tag).await, (ended, None));
        let said = format!("{:?}", row(&id).await.session.as_ref().unwrap().usage);
        assert!(
            meanwhile.is_none() || said.contains("calls: 5"),
            "{tag}: {said}"
        );
        assert_eq!(finish(store.catalog(), 0).await, 0, "{tag}: not finished");
    }

    // Hidden by someone else than its person, or by a record sent for no one to read, it isn't theirs to finish: what
    // holds some of it stays readable. Nor does more go with one of theirs than its forget takes: not a part that shares
    // nothing with it, though a version kept whole went with it.
    let hold = async |id: &str, source: &str, which: &str| -> Episode {
        let said = format!("User: more {which}");
        let mut e = Episode::sourced(source, said.as_bytes(), &["user:alice@acme.com"]);
        e.document = Some(format!("sessions/{id}/conversation{which}"));
        let one = std::slice::from_ref(&e);
        now()
            .commit(&scope, "alice@acme.com", one, &[])
            .await
            .unwrap();
        e
    };
    for tag in ["others", "sent", "wide"] {
        let id = begun(0, tag).await;
        let named = part(&id).await;
        let mut of = named["episode_id"].as_str().unwrap().to_string();
        let source = now().current_episodes(&scope).await.unwrap()[&of]
            .source
            .clone();
        let stays = match tag {
            "wide" => {
                hold(&id, &source, "").await;
                hold(&id, &source, "/0000000090-0000000095").await
            }
            _ => hold(&id, &source, "/0000000000-0000000003").await,
        };
        match tag {
            "others" => {
                let target = AclTarget::Episode(of.clone());
                let hid = now().change_acl(&scope, "acl-feed", &target, &no_one).await;
                assert_eq!(hid.unwrap(), 1);
            }
            "sent" => {
                let mut e = Episode::sourced("jira:acme", b"User: more", &[&no_one[0]]);
                e.document = Some(format!("sessions/{id}/conversation/0000000001-0000000003"));
                let one = std::slice::from_ref(&e);
                now()
                    .commit(&scope, "alice@acme.com", one, &[])
                    .await
                    .unwrap();
                of = e.episode_id;
            }
            _ => {
                held[0].once_forgotten(&scope, move |h| {
                    let ledger = table(memstore::SYSTEM_NS, memstore::LEDGER);
                    *h.unheard.lock().unwrap() = Some(ledger.clone());
                    *h.fails.lock().unwrap() = Some(ledger);
                });
                let (status, said) = sent(0, "/forget", named.clone()).await;
                *held[0].fails.lock().unwrap() = None;
                assert_eq!(status, 503, "{said}");
                is_hidden(&named, tag).await;
            }
        }
        let log = async || {
            let rows = memstore::qa_log::list_ids(&now(), &scope, &[&id]).await;
            format!("{:?}", rows.unwrap())
        };
        let whole = log().await;
        let finished = finish(store.catalog(), 0).await;
        let all = now().current_episodes(&scope).await.unwrap();
        assert_eq!(all[&of].acl, no_one, "{tag}");
        assert_eq!(all[&stays.episode_id].acl, stays.acl, "{tag}: forgotten");
        assert_eq!(finished, usize::from(tag == "wide"), "{tag}");
        assert_eq!(log().await == whole, tag != "wide", "{tag}");
    }
}

/// A person's dismissal of a decision wins over its being applied, by a person or for having waited, on another server:
/// whichever of the two is held once it read the decision, before what it writes lands, while the other lands, or both
/// wait on one server to be committed together. What is applied beside it is applied all the same. A dismissal of which
/// only the review landed, as a server of before writes it first, keeps it from being applied too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_decision_dismissed_as_another_server_applies_it_stays_dismissed() {
    if !crate::own_process(
        "offboarding::a_decision_dismissed_as_another_server_applies_it_stays_dismissed",
    ) {
        return;
    }
    let (_dir, store, s, issuer) = crate::dream_prune::serve_acme().await;
    crate::dream_prune::extracts(&s, true).await;
    let acme = Scope::org("acme").unwrap();
    let alice = id_token(&issuer, "alice@acme.com");
    let catalog = store.catalog();
    let slow = sends_again(&catalog, &store);
    let held = servers(&store, &issuer, vec![slow.clone()]).await.remove(0);
    let ask = |server: &str, op: &'static str, id: &str| {
        let (url, alice) = (format!("{server}/admin"), alice.clone());
        let req = json!({"op": op, "org": "acme", "view": "org", "id": id});
        async move { crate::isolation::post(&url, &alice, &req).await }
    };
    let decisions = || async {
        let (status, body) = ask(&s, "dream_decisions", "").await;
        assert_eq!(status, 200, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        v["result"]["decisions"].as_array().unwrap().clone()
    };
    let mut seen = vec![];
    for (n, (who, held_is)) in [
        ("person", "apply"),
        ("person", "dismiss"),
        ("wait", "apply"),
        ("wait", "dismiss"),
        ("person", "both"),
        ("person", "apply, a review"),
        ("wait", "apply, a review"),
    ]
    .into_iter()
    .enumerate()
    {
        // Two decisions wait: the first is dismissed.
        let things = 10 * n + 10..10 * n + 12;
        crate::access_flow::endings_waiting(&store, things.clone()).await;
        let of = |i: usize, ds: &[Value]| {
            let name = format!("\"thing-{i}\"");
            ds.iter().find(|d| d.to_string().contains(&name)).cloned()
        };
        let up = Instant::now();
        let id = loop {
            let ds = decisions().await;
            if let (Some(d), Some(_)) = (of(things.start, &ds), of(things.start + 1, &ds)) {
                break d["id"].as_str().unwrap().to_string();
            }
            assert!(up.elapsed() < Duration::from_secs(30), "{ds:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let (reached, at) = tokio::sync::oneshot::channel();
        let (go, wait) = tokio::sync::oneshot::channel();
        let ns = NamespaceIdent::new(acme.namespace());
        let hold = Held {
            ns,
            reached,
            go: wait,
        };
        *slow.late.lock().unwrap() = Some((memstore::EPISODES, 1, hold));
        let apply = |server: String, catalog: Arc<dyn Catalog>| {
            let (acme, req) = (acme.clone(), ask(&server, "apply_dream_decision", &id));
            async move {
                match who {
                    "person" => drop(req.await),
                    _ => {
                        use memstore::server::dream_review::apply_waited;
                        let n = apply_waited(&Store::new(catalog), &acme, 0).await;
                        n.unwrap();
                    }
                }
            }
        };
        let dismiss = |server: &str, id: &str| {
            let req = ask(server, "dismiss_dream_decision", id);
            async move {
                let (status, body) = req.await;
                assert_eq!(status, 200, "{body}");
            }
        };
        let other = things.start + 1;
        let first = match held_is {
            "dismiss" => tokio::spawn(dismiss(&held, &id)),
            // What both wait behind.
            "both" => {
                let id = of(other, &decisions().await).unwrap()["id"].clone();
                tokio::spawn(dismiss(&held, id.as_str().unwrap()))
            }
            _ => tokio::spawn(apply(held.clone(), slow.clone())),
        };
        tokio::time::timeout(Duration::from_secs(60), at)
            .await
            .expect("the first is written")
            .unwrap();
        let mut both = vec![];
        match held_is {
            "apply" => dismiss(&s, &id).await,
            "dismiss" => apply(s.clone(), catalog.clone()).await,
            "both" => {
                both.push(tokio::spawn(dismiss(&held, &id)));
                tokio::time::sleep(Duration::from_millis(700)).await;
                both.push(tokio::spawn(apply(held.clone(), slow.clone())));
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
            _ => {
                use memstore::dream::{REVIEW_SOURCE, REVIEWED};
                let record = store.current_episodes(&acme).await.unwrap()[&id].clone();
                let review = Episode::sourced(REVIEW_SOURCE, br#"{"action":"dismiss"}"#, &["*"])
                    .version_of(&format!("{REVIEWED}{}", record.document.unwrap()));
                store
                    .commit_derived(&acme, "alice@acme.com", &[review], &[], &[], &[])
                    .await
                    .unwrap();
            }
        }
        go.send(()).unwrap();
        first.await.unwrap();
        for t in both {
            t.await.unwrap();
        }
        // As the server lists them, once it read what the other wrote.
        let should = match (who, held_is) {
            (_, "both") => ("dismissed", "dismissed"),
            ("wait", "apply, a review") => ("waiting", "applied"),
            (_, "apply, a review") => ("waiting", "waiting"),
            ("wait", _) => ("dismissed", "applied"),
            _ => ("dismissed", "waiting"),
        };
        let up = Instant::now();
        let (one, two) = loop {
            let ds = decisions().await;
            let status = |i| of(i, &ds).map(|d| d["status"].as_str().unwrap().to_string());
            let now = (status(things.start).unwrap(), status(other).unwrap());
            if (now.0.as_str(), now.1.as_str()) == should || up.elapsed() > Duration::from_secs(10)
            {
                break now;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        store.invalidate(&acme.namespace(), memstore::EPISODES);
        let read = store.current_episodes(&acme).await.unwrap()[&id]
            .acl
            .clone();
        let everyone = read == [format!("group:{}", auth::acl::org_wide("acme"))];
        if (one.as_str(), two.as_str(), everyone) != (should.0, should.1, false) {
            seen.push((who, held_is, one, two, everyone));
        }
    }
    assert!(seen.is_empty(), "not as they should be: {seen:?}");
}

/// Every file under `root`, with its size and when it was last written.
fn tree(root: &Path) -> std::collections::BTreeMap<PathBuf, (u64, std::time::SystemTime)> {
    let (mut out, mut stack) = (std::collections::BTreeMap::new(), vec![root.to_path_buf()]);
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let m = e.metadata().unwrap();
            match m.is_dir() {
                true => stack.push(e.path()),
                false => {
                    out.insert(e.path(), (m.len(), m.modified().unwrap()));
                }
            }
        }
    }
    out
}

/// The count of what authors forgot: only what the author named by the record hid, and hides still, is counted as theirs
/// to erase, and the rest by why it is kept. It opens no stored text, writes nothing and names no one.
#[tokio::test(flavor = "multi_thread")]
async fn what_authors_forgot_is_counted_without_opening_or_changing_anything() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let url = servers(&store, &issuer, vec![store.catalog()])
        .await
        .remove(0);
    for req in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "xqteam"}),
    ] {
        admin(&url, req).await;
    }
    let (acme, team) = (
        Scope::org("acme").unwrap(),
        Scope::team("acme", "xqteam").unwrap(),
    );
    let carol = "carol@acme.com";
    let hers = |rest: &str| format!("mcp:remember_memory:{carol}:{rest}");
    let no_one = [memstore::FORGOTTEN.to_string()];
    let mut ids: Vec<String> = vec![];
    // One of her records, saved.
    let mut save = async |scope: &Scope, source: &str, doc: Option<&str>, text: &str| -> Episode {
        store.ensure_scope(scope).await.unwrap();
        let mut e = Episode::sourced(source, text.as_bytes(), &["user:carol@acme.com"]);
        if let Some(d) = doc {
            e = e.version_of(d);
        }
        let one = std::slice::from_ref(&e);
        store.commit(scope, carol, one, &[]).await.unwrap();
        ids.push(e.episode_id.clone());
        e
    };
    let hide = async |scope: &Scope, by: &str, e: &Episode| {
        let of = AclTarget::Episode(e.episode_id.clone());
        let n = store.change_acl(scope, by, &of, &no_one).await.unwrap();
        assert_eq!(n, 1);
    };
    // Forgotten by her.
    let forget = async |scope: &Scope, e: &Episode| {
        let went = store.forget(scope, carol, &e.episode_id, |_| true).await;
        assert!(went.unwrap());
    };
    let block = |n: u64| format!("transcripts/claude-code/s1/t{n:010}");
    let said = hers("memstore:transcript:claude-code::s1");

    // Hers to erase: a note with the copy of it that went in the same commit, a session's record, and a block of
    // messages a later version stands in for.
    let note = save(&acme, &hers("notes"), None, "xqnote").await;
    let copy = save(&acme, "otel:claude-code:s1:a", None, "xqcopywith").await;
    let copies = |s: &str| s.starts_with("otel:");
    let theirs = |s: &str| s == hers("notes");
    let also: [(String, &memstore::IsAuthor<'_>); 1] = [(copy.episode_id.clone(), &copies)];
    let went = store.forget_with(&acme, carol, &note.episode_id, &theirs, &also);
    assert_eq!(went.await.unwrap(), Some(vec![true]));
    let session = save(&acme, &hers("memstore:session:s1"), None, "xqsession").await;
    forget(&acme, &session).await;
    let old = save(&acme, &said, Some(&block(1)), "xqblockold").await;
    save(&acme, &said, Some(&block(1)), "xqblocknew").await;
    forget(&acme, &old).await;
    // Kept: a block nothing stands in for, a copy forgotten alone, a note the server wrote, and what someone else or
    // the server hid, under her name or its own.
    let last = save(&acme, &said, Some(&block(101)), "xqblocklast").await;
    forget(&acme, &last).await;
    let alone = save(&acme, "otel:claude-code:s1:b", None, "xqcopyalone").await;
    forget(&acme, &alone).await;
    let kept = save(&acme, &hers("keep:work:pricing"), None, "xqkeptnote").await;
    forget(&acme, &kept).await;
    let other = save(&acme, &hers("notes"), None, "xqbyalice").await;
    hide(&acme, "alice@acme.com", &other).await;
    let about = save(&acme, &hers("memstore:about"), None, "xqabout").await;
    hide(&acme, "memstore", &about).await;
    let shared = "mcp:remember_memory:memstore:memstore:shared";
    let shared = save(&acme, shared, None, "xqsharednote").await;
    hide(&acme, "memstore", &shared).await;
    // Hidden by her with nothing to say that it was a forget.
    let unsaid = save(&acme, &hers("notes"), None, "xqunsaid").await;
    hide(&acme, carol, &unsaid).await;
    // Its rows and the ledger say two things.
    let unclear = save(&acme, &hers("notes"), None, "xqunclear").await;
    let mut ahead = unclear.clone();
    ahead.acl = no_one.to_vec();
    ahead.recorded_at = Some(memstore::now_micros() + 3_600_000_000);
    store.commit(&acme, carol, &[ahead], &[]).await.unwrap();
    store.commit(&acme, carol, &[unclear], &[]).await.unwrap();
    // The mark that a conversation was forgotten whole. What is of it goes with any purge, so isn't counted.
    let of_gone = hers("memstore:transcript:claude-code::s2");
    let gone = "transcripts/claude-code/s2/t0000000001";
    let gone = save(&acme, &of_gone, Some(gone), "xqwhole").await;
    hide(&acme, carol, &gone).await;
    let mark = b"Its author forgot this session.";
    let mark = Episode::sourced(&of_gone, mark, &[memstore::FORGOTTEN])
        .version_of("transcripts/claude-code/s2/t0000000000")
        .without_text_index();
    store.commit(&acme, carol, &[mark], &[]).await.unwrap();
    // Nor is one given back, one deleted at its source since, or one she reads.
    let back = save(&acme, &hers("notes"), None, "xqback").await;
    hide(&acme, carol, &back).await;
    let of = AclTarget::Episode(back.episode_id.clone());
    let readers = [format!("user:{carol}")];
    store.change_acl(&acme, "ops", &of, &readers).await.unwrap();
    let deleted = save(&acme, &hers("notes"), None, "xqdeleted").await;
    forget(&acme, &deleted).await;
    let of = AclTarget::Episode(deleted.episode_id.clone());
    store.retract_episodes(&acme, "test", &of).await.unwrap();
    let reads = save(&acme, &hers("notes"), None, "xqreads").await;
    // A fact of it she forgot, and its sentence.
    let fact = Fact::new("deal:xqfact", "says", "xqsays").from_episodes(&[&reads]);
    let one = std::slice::from_ref(&fact);
    store.commit(&acme, "extractor", &[], one).await.unwrap();
    let sentence = Some("xqsentence of the fact");
    let forgot = store.forget_fact(&acme, carol, &fact.fact_id, sentence);
    forgot.await.unwrap();
    // The team's own.
    let theirs = save(&team, &hers("notes"), None, "xqteamnote").await;
    forget(&team, &theirs).await;
    // The log: a row that cites the note, one a later row of its session stands in for, and that one.
    let log = async |id: &str, cites: &str, replaces: &str| {
        let ns = acme.namespace();
        let table = store.write_target(&ns, memstore::QA_LOG);
        let text = |v: &str| {
            Arc::new(arrow_array::StringArray::from(vec![v.to_string()])) as arrow_array::ArrayRef
        };
        let now = || memstore::ts([Some(memstore::now_micros())]);
        let columns = vec![
            ("commit_id", text(&uuid::Uuid::new_v4().to_string())),
            ("answer_id", text(id)),
            ("asker", text(carol)),
            ("question", text("xqask")),
            ("cited", text("")),
            ("episodes", text(cites)),
            ("replaces", text(replaces)),
            ("asked_at", now()),
            ("recorded_at", now()),
        ];
        let again = memstore::OnConflict::Recommit;
        memstore::appended(&*store.catalog(), &table.await.unwrap(), columns, again)
            .await
            .unwrap();
    };
    log("xqone", &note.episode_id, "").await;
    log("xqtwo", "", "").await;
    log("xqtwo", "", &session.episode_id).await;

    // No text can be opened, and nothing changes.
    let bodies: Vec<PathBuf> = (tree(dir.path()).into_keys())
        .filter(|p| p.parent().is_some_and(|d| d.ends_with("bodies")))
        .collect();
    assert!(bodies.len() >= ids.len(), "{bodies:?}");
    let mode = |m: u32| {
        for b in &bodies {
            std::fs::set_permissions(b, std::fs::Permissions::from_mode(m)).unwrap();
        }
    };
    mode(0);
    let before = tree(dir.path());
    let operator = Actor {
        user: "svc:platform".into(),
        superuser: true,
        ..Actor::default()
    };
    let counted = memstore::offboard::forgotten::count(&store, &operator, "acme").await;
    let after = tree(dir.path());
    mode(0o644);
    let counted = counted.unwrap();
    assert!(before == after, "a count changed a file");

    let sum = |texts: &[&str]| json!({"records": texts.len(), "bytes": texts.concat().len()});
    let scopes = counted["scopes"].as_array().unwrap();
    let of = |s: &str| scopes.iter().find(|v| v["scope"] == s).unwrap();
    let (own, teams) = (of("org"), of("team"));
    assert_eq!(scopes.len(), 2, "{counted}");
    let hers = ["xqnote", "xqcopywith", "xqsession", "xqblockold"];
    assert_eq!(own["forgotten"], sum(&hers), "{own}");
    assert_eq!(own["last_7_days"], sum(&hers), "{own}");
    assert_eq!(
        own["kinds"],
        json!({"note": sum(&["xqnote"]), "trace_copy": sum(&["xqcopywith"]),
               "session_record": sum(&["xqsession"]), "message_block": sum(&["xqblockold"])}),
    );
    assert_eq!(
        own["kept"],
        json!({"last_block": sum(&["xqblocklast"]), "trace_copy": sum(&["xqcopyalone"]),
               "server_note": sum(&["xqkeptnote"]), "by_other": sum(&["xqbyalice"]),
               "by_server": sum(&["xqabout", "xqsharednote"]), "unclear": sum(&["xqunclear"]), "hidden": sum(&["xqunsaid"]),
               "session_mark": sum(&["Its author forgot this session."])}),
    );
    let n = |k: &str| own[k].as_u64().unwrap();
    assert_eq!(
        (n("no_text"), n("facts"), n("sentences"), n("log_rows")),
        (0, 1, 1, 2),
        "{own}"
    );
    assert_eq!(teams["forgotten"], sum(&["xqteamnote"]), "{teams}");
    assert_eq!(counted["not_counted"].as_array().unwrap().len(), 1);
    let said = counted.to_string();
    for word in ["xq", "carol", "alice", "remember", "transcripts"] {
        assert!(!said.contains(word), "{word}: {said}");
    }
    assert!(ids.iter().all(|id| !said.contains(id.as_str())), "{said}");
    // The operator asks a server, and gets the same.
    let asked = admin(&url, json!({"op": "count_forgotten", "org": "acme"})).await;
    assert_eq!(asked["scopes"][0]["forgotten"], scopes[0]["forgotten"]);
}

/// Every row of `table` in `scope` that holds `word` in a text column, as its columns.
async fn rows_saying(store: &Store, scope: &Scope, table: &str, word: &str) -> usize {
    use arrow_array::Array as _;
    let mut found = 0;
    let rows = store.side_rows_now(&scope.namespace(), table).await;
    for b in rows.unwrap().iter() {
        for i in 0..b.num_rows() {
            let says = b.columns().iter().any(|c| {
                let c = c.as_any().downcast_ref::<arrow_array::StringArray>();
                c.is_some_and(|c| !c.is_null(i) && c.value(i).contains(word))
            });
            found += usize::from(says);
        }
    }
    found
}

/// A purge erases the text of what its author forgot, and what is drawn from it, only where it is switched on and nothing
/// says otherwise. Stopped at any step it finishes when run again. The row that keeps the record out stays, and names
/// nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_purge_erases_what_its_author_forgot_and_nothing_else() {
    if !crate::own_process("offboarding::a_purge_erases_what_its_author_forgot_and_nothing_else") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let acme = Scope::org("acme").unwrap();
    store.ensure_scope(&acme).await.unwrap();
    let ns = acme.namespace();
    let carol = "carol@acme.com";
    let hers = |rest: &str| format!("mcp:remember_memory:{carol}:{rest}");
    let made = |source: &str, doc: Option<&str>, text: &str| {
        let mut e = Episode::sourced(source, text.as_bytes(), &["user:carol@acme.com"]);
        if let Some(d) = doc {
            e = e.version_of(d);
        }
        e
    };
    let save = async |e: &Episode| {
        let one = std::slice::from_ref(e);
        store.commit(&acme, carol, one, &[]).await.unwrap();
    };
    let forget = async |e: &Episode| {
        let went = store.forget(&acme, carol, &e.episode_id, |_| true).await;
        assert!(went.unwrap());
    };
    let block = |n: u64| format!("transcripts/claude-code/s1/t{n:010}");
    let said = hers("memstore:transcript:claude-code::s1");

    // Forgotten by her: a note and one more under the same name, a pasted text named by its first words, and a block of
    // messages with a later version.
    let mut note = made(&hers("xqname one"), Some("xqname document"), "xqgone note");
    note.about = vec!["deal:xqname".into()];
    let twin = made(&hers("xqname one"), Some("xqname document"), "xqgone twin");
    let paste = made(
        &hers("memstore:learn:paste:xqname words"),
        None,
        "xqgone paste",
    );
    let old = made(&said, Some(&block(1)), "xqgone block");
    // And one she sent saying it is about what an erased one's row says.
    let mut sent = made(&hers("xqname sent"), Some("xqname document"), "xqgone sent");
    sent.about = vec![format!("memstore:erased:{}", uuid::Uuid::new_v4())];
    let gone = [&note, &twin, &paste, &old, &sent];
    for e in gone {
        save(e).await;
    }
    save(&made(&said, Some(&block(1)), "xqstays block")).await;
    let fact = Fact::new("deal:one", "says", "xqgone fact").from_episodes(&[&note]);
    let one = std::slice::from_ref(&fact);
    store.commit(&acme, "extractor", &[], one).await.unwrap();
    // An answer that cites it, in a log that an older version wrote last.
    let me = memstore::Principal::from_parts(carol.into(), vec![]);
    let cited = json!({"question": "xqgone question", "cited": [fact.fact_id]});
    let logged = memstore::qa_log::log(&store, &acme, &me, &cited).await;
    logged.unwrap();
    last_written_without(&store.catalog(), &acme, memstore::QA_LOG, "replaces").await;
    let store = Store::new(store.catalog()).with_index_base(store.index_base().to_string());
    for e in gone {
        forget(e).await;
    }
    // Until a purge, an operator gives any of them back.
    for e in [&note, &sent] {
        let of = AclTarget::Episode(e.episode_id.clone());
        let back = [format!("user:{carol}")];
        let back = store.change_acl(&acme, "ops", &of, &back).await.unwrap();
        assert_eq!(back, 1);
        forget(e).await;
    }
    // Hidden, and not to be erased: the server's own note, a block nothing stands in for, one an operator hid, and one
    // nothing shows to be a forget.
    let kept = [
        made(&hers("keep:work:pricing"), None, "xqstays kept"),
        made(&said, Some(&block(101)), "xqstays last"),
    ];
    for e in &kept {
        save(e).await;
        forget(e).await;
    }
    for (by, text) in [("ops", "xqstays ops"), (carol, "xqstays unsaid")] {
        let e = made(&hers("notes"), None, text);
        save(&e).await;
        let of = AclTarget::Episode(e.episode_id.clone());
        let no_one = [memstore::FORGOTTEN.to_string()];
        assert_eq!(store.change_acl(&acme, by, &of, &no_one).await.unwrap(), 1);
    }
    // Read by her still, but one fact of it she forgot.
    let read = made(&hers("notes"), None, "xqstays read");
    save(&read).await;
    let single = Fact::new("deal:two", "says", "xqgone single").from_episodes(&[&read]);
    let one = std::slice::from_ref(&single);
    store.commit(&acme, "extractor", &[], one).await.unwrap();
    let sentence = Some("xqstays sentence");
    let forgot = store.forget_fact(&acme, carol, &single.fact_id, sentence);
    forgot.await.unwrap();

    // The versions of her profile, whose lines hold her notes' words: one that names a note she forgot, and one that
    // names none.
    let profile = |of: &Episode, text: &str| {
        let line = json!({"text": text, "from": of.episode_id, "notes": [of.episode_id]});
        let body = json!({"lines": [line]}).to_string();
        made(&hers("memstore:profile"), Some("profile-mine/c"), &body)
    };
    save(&profile(&paste, "xqline of a forgotten note")).await;
    save(&profile(&read, "xqstays line")).await;

    let stays = ["block", "kept", "last", "ops", "unsaid", "read", "line"];
    let stays = stays.map(|w| format!("xqstays {w}"));
    let texts = |word: &str| {
        let bodies = |p: &PathBuf| p.parent().is_some_and(|d| d.ends_with("bodies"));
        files_with(dir.path(), word)
            .into_iter()
            .filter(|p| bodies(p))
            .count()
    };
    let names = async || {
        let mut n = 0;
        for word in ["xqname", "xqgone"] {
            for table in [memstore::EPISODES, memstore::FACTS] {
                n += rows_saying(&store, &acme, table, word).await;
            }
        }
        n
    };
    let set = |k: &str, v: &str| {
        // SAFETY: this test runs in a process of its own (`own_process`).
        unsafe { std::env::set_var(k, v) };
    };
    let now = || Store::new(store.catalog()).with_index_base(store.index_base().to_string());
    let named = names().await;

    // Off, a purge takes none of it; on, none put within the hour.
    let done = now().purge_retracted_in(&ns).await.unwrap();
    assert_eq!((done.episodes, done.left_for_later), (0, 0));
    assert_eq!((texts("xqgone"), names().await), (5, named));
    set("AMPUP_MEMORY_PURGE_FORGOTTEN", "on");
    let done = now().purge_retracted_in(&ns).await.unwrap();
    assert_eq!((done.episodes, done.left_for_later), (0, 5), "put just now");
    assert_eq!(texts("xqgone"), 5);
    let then = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
    for p in tree(dir.path()).into_keys() {
        if p.parent().is_some_and(|d| d.ends_with("bodies")) {
            let f = std::fs::File::options().write(true).open(p).unwrap();
            f.set_modified(then).unwrap();
        }
    }
    // Nor by night, before the grace is over.
    let plan = now().purge_plan(&acme, Duration::from_secs(86_400)).await;
    assert!(plan.unwrap().is_none());

    // Stopped before the rows are emptied, and before the texts go.
    set("AMPUP_MEMORY_TEST", "stop_before_rewrite=episodes");
    now().purge_retracted_in(&ns).await.unwrap_err();
    assert_eq!(texts("xqgone"), 5, "a text went before its row");
    set("AMPUP_MEMORY_TEST", "stop_before_texts=1");
    now().purge_retracted_in(&ns).await.unwrap_err();
    assert_eq!((texts("xqgone"), names().await), (5, 0));
    let of = AclTarget::Episode(note.episode_id.clone());
    let back = [format!("user:{carol}")];
    let back = now().change_acl(&acme, "ops", &of, &back).await.unwrap();
    assert_eq!(back, 0, "given back half erased");
    // Deleted by its source just then: that covers it, whatever its row says by now.
    let of = AclTarget::Source(note.source.clone());
    now().retract_episodes(&acme, "test", &of).await.unwrap();
    // And stopped once more when the texts are gone, before anything says so.
    set("AMPUP_MEMORY_TEST", "stop_after_texts=1");
    now().purge_retracted_in(&ns).await.unwrap_err();
    assert_eq!(texts("xqgone"), 0);
    set("AMPUP_MEMORY_TEST", "");
    now().purge_retracted_in(&ns).await.unwrap();
    let left = files_with(dir.path(), "xqgone");
    assert_eq!(left, Vec::<PathBuf>::new());
    assert_eq!(names().await, 0);
    assert_eq!(
        texts("xqline"),
        0,
        "a profile kept a forgotten note's words"
    );
    // Nor does one written back once the note's text is gone.
    save(&profile(&paste, "xqline written back")).await;
    now().purge_retracted_in(&ns).await.unwrap();
    assert_eq!(texts("xqline"), 0, "a profile written back");
    for word in &stays {
        assert_eq!(texts(word), 1, "{word} went");
    }
    let said = rows_saying(&store, &acme, memstore::QUOTES, "xqstays sentence").await;
    assert_eq!(said, 1, "the sentence that hides the fact said again");
    let done = now().purge_retracted_in(&ns).await.unwrap();
    assert_eq!((done.episodes, done.left_for_later), (0, 0), "again");

    // Each has the one row that says who forgot it, under a source of its own.
    let ids = gone.map(|e| e.episode_id.clone()).into();
    let by = now().episode_changers(&acme, &ids).await.unwrap();
    assert_eq!(by.len(), 5);
    assert!(by.values().all(|by| by == carol), "{by:?}");
    let rows = now().current_episodes(&acme).await.unwrap();
    let source = |e: &Episode| rows[&e.episode_id].source.clone();
    assert_eq!(
        source(&twin),
        hers(&format!("memstore:erased:{}", twin.episode_id))
    );
    assert_ne!(source(&twin), source(&note));
    assert_eq!(source(&old), old.source);

    // Deleted by its source half erased, or once erased, the same note sent again stays out. Saved again with no delete,
    // it is hers again.
    let me = memstore::Principal::from_parts(carol.into(), vec![]);
    let reads = async |s: &Store, e: &Episode| {
        let vis = s.fresh_visibility(&acme, memstore::MAIN).await.unwrap();
        vis.can_see_episode(&e.episode_id, &me)
    };
    save(&paste).await;
    assert!(reads(&store, &paste).await && reads(&now(), &paste).await);
    save(&profile(&paste, "xqstays again")).await;
    now().purge_retracted_in(&ns).await.unwrap();
    assert_eq!(texts("xqstays again"), 1, "a profile of a note saved again");
    forget(&paste).await;
    for e in [&note, &twin] {
        save(e).await;
        assert!(!reads(&store, e).await, "back after a delete");
        assert!(!reads(&now(), e).await, "back after a delete, built whole");
    }
    // So does one whose source was deleted once before it was saved.
    let before = made(&hers("xqlater"), None, "xqgone before");
    save(&before).await;
    let of = AclTarget::Source(before.source.clone());
    now().retract_episodes(&acme, "test", &of).await.unwrap();
    let one = made(&hers("xqlater"), None, "xqgone later");
    save(&one).await;
    assert!(reads(&now(), &one).await);
    forget(&one).await;
    let again = ["xqgone later", "xqgone paste"];
    let body = again.iter().flat_map(|w| files_with(dir.path(), w));
    for p in body.filter(|p| p.parent().is_some_and(|d| d.ends_with("bodies"))) {
        let f = std::fs::File::options().write(true).open(p).unwrap();
        f.set_modified(then).unwrap();
    }
    now().purge_retracted_in(&ns).await.unwrap();
    assert_eq!(again.map(texts), [0, 0], "forgotten again");
    let of = AclTarget::Source(one.source.clone());
    now().retract_episodes(&acme, "test", &of).await.unwrap();
    save(&one).await;
    assert!(!reads(&store, &one).await && !reads(&now(), &one).await);
}

/// A sentence someone forgot is in no part of a search's answer that is taken from the whole note rather than from the
/// passage found: a note named by its id or its session's, its title, a fact's excerpt, the list of what arrived, and
/// what `ask_memory` gives its model. The rest of the note stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_sentence_is_in_no_part_of_a_search_answer() {
    if !crate::own_process("offboarding::a_forgotten_sentence_is_in_no_part_of_a_search_answer") {
        return;
    }
    let prompts: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let model = crate::advice_versions::model(prompts.clone()).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_LLM", "openai"),
            ("AMPUP_MEMORY_LLM_URL", model.as_str()),
            ("AMPUP_MEMORY_LLM_KEY", "stand-in"),
            ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
            ("AMPUP_MEMORY_ANSWER", "openai"),
            ("AMPUP_MEMORY_ANSWER_MODEL", "stand-in"),
            // A long note is several passages: one is found by its own words, and its title is the whole note's.
            ("AMPUP_MEMORY_CHUNKING", "on"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let url = servers(&store, &issuer, vec![store.catalog()])
        .await
        .remove(0);
    let create = json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"});
    admin(&url, create).await;
    let add = json!({"op": "add_member", "org": "acme", "user": "bob@acme.com", "role": "member"});
    admin(&url, add).await;
    let acme = Scope::org("acme").unwrap();
    let kept = |n: &str| format!("xqkept{n} rollback plan is in the gantry runbook");
    // Longer than a title is, so that a title holds a part of it only.
    let gone = |n: &str| {
        format!(
            "the xqgone{n} cutover moves to \"friday\" because the harbour office asked the whole platform group for \
             one more week of xqgone{n} checks"
        )
    };
    let session = "7c0b7a52-6f0e-4a57-9a51-1f4b8a0c4d11";
    let between = "the shelf holds spare lamps and tins\n\n".repeat(200);
    let mut ids = vec![];
    for (n, label, between) in [
        ("a", format!("session:{session}"), ""),
        ("b", "long".into(), between.as_str()),
    ] {
        let text = format!("{}\n\n{between}{}", gone(n), kept(n));
        let source = format!("mcp:remember_memory:alice@acme.com:{label}");
        let mut e = Episode::new(&source, text.as_bytes(), &["*"]);
        e.occurred_at = 1_790_000_000_000_000;
        let f = Fact::new(&format!("project:xqon{n}"), "plan", &kept(n)).from_episodes(&[&e]);
        store
            .commit(&acme, "test", std::slice::from_ref(&e), &[f])
            .await
            .unwrap();
        ids.push(e.episode_id);
    }
    // The same words in a record kept as JSON, which writes them otherwise: a thread she saved too.
    let said = [gone("c").replace("moves to", "moves\nto"), kept("c")];
    let said = said.map(|t| json!({"ts": "1", "author": "dana", "text": t}));
    let thread = json!({"channel": "c", "messages": said}).to_string();
    let copy = Episode::new(
        "mcp:remember_memory:alice@acme.com:c",
        gone("c").as_bytes(),
        &["*"],
    );
    let thread = ["slack:c:1", "mcp:remember_memory:alice@acme.com:thread"]
        .map(|source| Episode::new(source, thread.as_bytes(), &["*"]));
    for e in thread.iter().chain([&copy]) {
        let e = std::slice::from_ref(e);
        store.commit(&acme, "test", e, &[]).await.unwrap();
    }
    ids.push(copy.episode_id);
    let call = |name: &str, args: Value| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        ("/mcp", call)
    };
    let search = |q: &str| ("/search", json!({"data": [[0, q, 10, null, 300]]}));
    let passages = json!({"find": "passages", "text": kept("b")});
    let passages = ("/query", json!({"data": [[0, passages]]}));
    let window = json!({"start_date": "2026-09-01", "end_date": "2026-09-30"});
    // What each asks, and which note's words are in its answer.
    let mut asks = vec![
        ("b", search(&kept("b"))),
        ("b", call("search_memory", window)),
        ("b", passages),
    ];
    for q in [ids[0].as_str(), session, "project:xqona"] {
        asks.push(("a", search(q)));
        asks.push(("a", call("ask_memory", json!({"question": q}))));
    }
    asks.push(("a", call("search_memory", json!({"query": ids[0]}))));
    let thread = thread[0].episode_id.as_str();
    asks.push(("c", search(thread)));
    asks.push(("c", call("ask_memory", json!({"question": thread}))));
    asks.push(("c", search(&gone("c"))));
    let ask = async |user: &str, (path, body): &(&str, Value)| {
        prompts.lock().unwrap().clear();
        let token = id_token(&issuer, &format!("{user}@acme.com"));
        let (status, said) = post(&format!("{url}{path}?org=acme"), &token, body).await;
        assert_eq!(status, 200, "{body}: {said}");
        // `ask_memory`'s answer is what its model was given: the stand-in writes none.
        let given = prompts.lock().unwrap();
        let given = given
            .iter()
            .filter(|p| p.starts_with("Write a short answer"));
        given.fold(said, |all, p| all + p)
    };
    let since = Instant::now();
    for (n, a) in &asks {
        while !ask("bob", a).await.contains(&format!("xqgone{n}")) {
            assert!(since.elapsed() < Duration::from_secs(60), "never in {a:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    for (n, id) in ["a", "b", "c"].iter().zip(&ids) {
        let forget = json!({"episode_id": id, "sentence": gone(n)});
        let said = ask("alice", &call("forget_memory", forget)).await;
        assert!(said.contains("forgot"), "{said}");
    }
    for (n, a) in &asks {
        let said = ask("bob", a).await;
        assert!(!said.contains("xqgone"), "{a:?}: {said}");
        if *n == "a" {
            assert!(said.contains("xqkepta"), "{a:?}: {said}");
        }
    }
}

/// A clear waits while something else deletes or takes back the org's memory, and empties it after. One that never began
/// leaves all as it was, the training log too: the directory couldn't be read, or the org was made again as it waited,
/// which asked again is no reason to refuse. One that stops partway has taken the org's calls out of that log.
#[tokio::test(flavor = "multi_thread")]
async fn a_clear_waits_its_turn_and_one_that_never_began_changes_nothing() {
    if !crate::own_process(
        "offboarding::a_clear_waits_its_turn_and_one_that_never_began_changes_nothing",
    ) {
        return;
    }
    let (dir, log) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", log.path());
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        // The server's copy of the directory is as old as what last read it.
        std::env::set_var("AMPUP_MEMORY_MAX_STALENESS_MS", "600000");
    }
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let served = DemoteMidForget::on(store.catalog());
    let issuer = start_idp().await;
    let url = servers(&store, &issuer, vec![served.clone()])
        .await
        .remove(0);
    let call = |org: &str| {
        let calls = log.path().join("v1");
        calls.join(org).join("a-call")
    };
    let clear = async |org: &str| {
        let body = json!({"op": "clear_org", "org": org, "confirm": org});
        admin_as(&url, ADMIN_KEY, body).await
    };
    let note = |org: &str| !files_with(dir.path(), &format!("xq{org}")).is_empty();
    for org in ["acme", "beta", "gamma", "delta"] {
        let make = json!({"op": "create_org", "org": org, "admin": "alice@acme.com"});
        admin(&url, make).await;
        let body = format!("xq{org} note");
        let one = memstore::Episode::new("notes", body.as_bytes(), &["*"]);
        let scope = Scope::org(org).unwrap();
        store.commit(&scope, "alice", &[one], &[]).await.unwrap();
        std::fs::create_dir_all(call(org).parent().unwrap()).unwrap();
        std::fs::write(call(org), "a call").unwrap();
    }

    let system = NamespaceIdent::new(memstore::SYSTEM_NS.into());
    let directory = TableIdent::new(system, memstore::DIRECTORY.into());
    *served.fails.lock().unwrap() = Some(directory);
    let (status, said) = clear("gamma").await;
    *served.fails.lock().unwrap() = None;
    assert_ne!(status, 200, "{said}");
    assert!(note("gamma") && call("gamma").exists(), "{said}");

    *served.refuses.lock().unwrap() = Some(NamespaceIdent::new("memory_org_delta".into()));
    let (status, said) = clear("delta").await;
    assert_ne!(status, 200, "{said}");
    assert!(!call("delta").exists(), "it stopped partway: {said}");

    let mut turns = vec![];
    for org in ["acme", "beta"] {
        let key = format!("purge:{}", Scope::org(org).unwrap());
        let deadline = chrono::Utc::now() + Duration::from_secs(30);
        let turn = memstore::writer::Turn::acquire(&store, &key, deadline).await;
        turns.push(turn.unwrap());
    }
    let again = async || {
        let again = ["org.delete", "org.purged", "org.create"];
        let again = again.map(|op| Event::new("svc:platform", op, "beta"));
        store.append_directory(&again).await.unwrap();
    };
    let meanwhile = async {
        // Long enough for both to have read the directory: nothing says when they have.
        tokio::time::sleep(Duration::from_secs(5)).await;
        let now = Directory::fresh(&store).await.unwrap();
        for org in ["acme", "beta"] {
            assert_eq!(now.orgs[org].cleared_at, 0, "{org}: it waits");
            assert!(note(org), "{org}");
        }
        again().await;
        for turn in turns {
            turn.finish().await;
        }
    };
    let (acme, beta, ()) = tokio::join!(clear("acme"), clear("beta"), meanwhile);
    assert_eq!(acme.0, 200, "{}", acme.1);
    assert!(!note("acme") && !call("acme").exists());
    assert_eq!(beta.0, 403, "{}", beta.1);
    assert!(note("beta") && call("beta").exists(), "the new org's");
    // Made again once more before it is asked, not since.
    again().await;
    let (status, said) = clear("beta").await;
    assert_eq!(status, 200, "{said}");
    assert!(!note("beta") && !call("beta").exists());
}

/// A catalog that can do three things while a delete or a save is at work.
struct Meanwhile {
    inner: Arc<dyn Catalog>,
    /// Once a table of this namespace is dropped, it is made again, as by a save that began before.
    again: std::sync::Mutex<Option<NamespaceIdent>>,
    /// And as the tables are listed after it, this org's delete ends, as another run ends it, and the org is made
    /// again, with a note.
    taken: std::sync::Mutex<Option<&'static str>>,
    /// Once a table is made in this org's namespace, the directory says the org is deleted.
    deleted: std::sync::Mutex<Option<&'static str>>,
    /// Where each table has a folder of its own under its name.
    apart: Option<String>,
}

impl Meanwhile {
    async fn on(dir: &Path, apart: bool) -> Arc<Meanwhile> {
        let warehouse = format!("file://{}/warehouse", dir.canonicalize().unwrap().display());
        Arc::new(Meanwhile {
            inner: platform::local_dir(dir).await.unwrap(),
            again: Default::default(),
            taken: Default::default(),
            deleted: Default::default(),
            apart: apart.then_some(warehouse),
        })
    }
}

impl std::fmt::Debug for Meanwhile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Meanwhile")
    }
}

#[async_trait::async_trait]
impl Catalog for Meanwhile {
    async fn list_namespaces(
        &self,
        parent: Option<&NamespaceIdent>,
    ) -> iceberg::Result<Vec<NamespaceIdent>> {
        self.inner.list_namespaces(parent).await
    }
    async fn create_namespace(
        &self,
        ns: &NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<iceberg::Namespace> {
        self.inner.create_namespace(ns, props).await
    }
    async fn get_namespace(&self, ns: &NamespaceIdent) -> iceberg::Result<iceberg::Namespace> {
        self.inner.get_namespace(ns).await
    }
    async fn namespace_exists(&self, ns: &NamespaceIdent) -> iceberg::Result<bool> {
        self.inner.namespace_exists(ns).await
    }
    async fn update_namespace(
        &self,
        ns: &NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        self.inner.update_namespace(ns, props).await
    }
    async fn drop_namespace(&self, ns: &NamespaceIdent) -> iceberg::Result<()> {
        self.inner.drop_namespace(ns).await
    }
    async fn list_tables(&self, ns: &NamespaceIdent) -> iceberg::Result<Vec<TableIdent>> {
        let next = self.again.lock().unwrap().is_none();
        let taken = (self.taken.lock().unwrap())
            .take_if(|org| next && Scope::org(org).unwrap().namespace() == ns.to_url_string());
        if let Some(org) = taken {
            let ops = ["org.purged", "org.create"].map(|op| Event::new("svc:platform", op, org));
            let store = Store::new(self.inner.clone());
            store.append_directory(&ops).await.unwrap();
            let scope = Scope::org(org).unwrap();
            store.ensure_scope(&scope).await.unwrap();
            let note = Episode::new("notes", b"xqnew note", &["*"]);
            (store.commit(&scope, "bob", &[note], &[]).await).unwrap();
        }
        self.inner.list_tables(ns).await
    }
    async fn create_table(
        &self,
        ns: &NamespaceIdent,
        mut creation: TableCreation,
    ) -> iceberg::Result<Table> {
        if let Some(warehouse) = &self.apart {
            let own = uuid::Uuid::new_v4().simple();
            let at = format!("{warehouse}/{}/{}/{own}", ns.to_url_string(), creation.name);
            creation.location = Some(at);
        }
        let made = self.inner.create_table(ns, creation).await?;
        let gone = (self.deleted.lock().unwrap())
            .take_if(|org| Scope::org(org).unwrap().namespace() == ns.to_url_string());
        if let Some(org) = gone {
            let deleted = Event::new("svc:platform", "org.delete", org);
            let store = Store::new(self.inner.clone());
            store.append_directory(&[deleted]).await.unwrap();
        }
        Ok(made)
    }
    async fn load_table(&self, table: &TableIdent) -> iceberg::Result<Table> {
        self.inner.load_table(table).await
    }
    async fn drop_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        let again = (self.again.lock().unwrap()).take_if(|ns| ns == table.namespace());
        let Some(ns) = again else {
            return self.inner.drop_table(table).await;
        };
        let was = self.inner.load_table(table).await?;
        self.inner.drop_table(table).await?;
        let creation = TableCreation::builder()
            .name(table.name().into())
            .schema((**was.metadata().current_schema()).clone())
            .build();
        self.inner.create_table(&ns, creation).await?;
        Ok(())
    }
    async fn purge_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        self.inner.purge_table(table).await
    }
    async fn table_exists(&self, table: &TableIdent) -> iceberg::Result<bool> {
        self.inner.table_exists(table).await
    }
    async fn rename_table(&self, src: &TableIdent, dest: &TableIdent) -> iceberg::Result<()> {
        self.inner.rename_table(src, dest).await
    }
    async fn register_table(&self, table: &TableIdent, location: String) -> iceberg::Result<Table> {
        self.inner.register_table(table, location).await
    }
    async fn update_table(&self, commit: TableCommit) -> iceberg::Result<Table> {
        self.inner.update_table(commit).await
    }
}

/// Deletes the metadata file of `org`'s table of facts in `dir`: the catalog still lists it, and can't load it. The
/// table's other files.
fn unloadable(dir: &Path, org: &str) -> Vec<PathBuf> {
    let facts = dir.join(format!("warehouse/memory_org_{org}/facts"));
    let files = files_with_bytes(&facts, b"");
    let (meta, rest): (Vec<_>, Vec<_>) =
        (files.into_iter()).partition(|p| p.to_string_lossy().ends_with(".metadata.json"));
    assert!(!meta.is_empty() && !rest.is_empty(), "{org}");
    for p in meta {
        std::fs::remove_file(p).unwrap();
    }
    rest
}

/// A delete of an org says it is done once nothing of the org is in the catalog or in storage, and a clear leaves tables
/// that work, with these meanwhile:
/// - a table the catalog lists and can't load, as its metadata file is gone;
/// - a table made again as it was dropped: it goes with a delete, and is the org's own in a clear;
/// - and where the org itself was made again by then, it is the new org's, and is left;
/// - files that go on landing in a table for a while;
/// - a save that began before and makes its tables only then: refused, and it makes none.
///
/// And where a table's folder can't be told by its name, one that can't be loaded keeps every file, and the delete says
/// it isn't done. Another org's memory stays through all of it, and the directory opens again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_ends_with_nothing_of_the_org_left_whatever_is_made_or_lost_meanwhile() {
    let owner = Actor {
        user: "owner@acme.com".into(),
        superuser: true,
        owner: true,
        ..Default::default()
    };
    let filled = async |dir: &Path, apart: bool, orgs: &[&str]| {
        let catalog = Meanwhile::on(dir, apart).await;
        let store =
            Store::new(catalog.clone()).with_index_base(dir.join("index").display().to_string());
        store.ensure_scope(&Scope::Org).await.unwrap();
        for org in orgs {
            let make = json!({"op": "create_org", "org": org, "admin": "alice@acme.com"});
            let make = serde_json::from_value(make).unwrap();
            let made = memstore::people::directory::apply(&store, &owner, &make).await;
            made.unwrap();
            let one = Episode::new("notes", format!("xq{org} note").as_bytes(), &["*"]);
            let fact = Fact::new("alice", "said", &format!("xq{org}")).from_episodes(&[&one]);
            let scope = Scope::org(org).unwrap();
            (store.commit(&scope, "alice", &[one], &[fact]).await).unwrap();
        }
        (catalog, store)
    };
    let delete = async |store: &Store, org: &str| {
        let gone = json!({"op": "delete_org", "org": org, "confirm": org});
        let gone = serde_json::from_value(gone).unwrap();
        memstore::people::directory::apply(store, &owner, &gone).await
    };
    let ns = |org: &str| NamespaceIdent::new(Scope::org(org).unwrap().namespace());

    let dir = tempfile::tempdir().unwrap();
    let orgs = ["acme", "beta", "gamma", "delta", "late", "taken", "other"];
    let (catalog, store) = filled(dir.path(), false, &orgs).await;
    let folder = |org: &str| dir.path().join(format!("warehouse/memory_org_{org}"));
    let nothing_left = async |org: &str| {
        assert!(!catalog.namespace_exists(&ns(org)).await.unwrap(), "{org}");
        let left = files_with_bytes(&folder(org), b"");
        assert!(left.is_empty(), "{org}: {left:?}");
    };

    unloadable(dir.path(), "acme");
    delete(&store, "acme").await.unwrap();
    nothing_left("acme").await;

    *catalog.again.lock().unwrap() = Some(ns("beta"));
    delete(&store, "beta").await.unwrap();
    assert!(catalog.again.lock().unwrap().is_none());
    nothing_left("beta").await;

    *catalog.again.lock().unwrap() = Some(ns("taken"));
    *catalog.taken.lock().unwrap() = Some("taken");
    let left = format!("{:#}", delete(&store, "taken").await.unwrap_err());
    assert!(left.contains("what is in it now is left"), "{left}");
    let read = Store::new(catalog.clone());
    let scope = Scope::org("taken").unwrap();
    assert_eq!(read.current_episodes(&scope).await.unwrap().len(), 1);
    assert!(!files_with(&folder("taken"), "xqnew").is_empty());
    assert!(files_with(&folder("taken"), "xqtaken").is_empty());

    // Another server's save: it hasn't written there since the delete.
    let other = Store::new(catalog.clone());
    let refused = other.ensure_scope(&Scope::org("beta").unwrap()).await;
    let refused = format!("{:#}", refused.unwrap_err());
    assert!(refused.contains(memstore::retry::DELETED), "{refused}");
    nothing_left("beta").await;

    // And one whose org is deleted as it makes a table.
    let feedback = TableIdent::new(ns("late"), "feedback".into());
    catalog.drop_table(&feedback).await.unwrap();
    *catalog.deleted.lock().unwrap() = Some("late");
    let refused = other.ensure_scope(&Scope::org("late").unwrap()).await;
    let refused = format!("{:#}", refused.unwrap_err());
    assert!(refused.contains(memstore::retry::DELETED), "{refused}");
    // The table it made goes with the delete.
    assert!(catalog.table_exists(&feedback).await.unwrap());
    delete(&store, "late").await.unwrap();
    nothing_left("late").await;

    // Files land in the log for a second and a half: the delete outlasts them.
    let (log, still) = (folder("gamma").join("qa_log"), catalog.clone());
    let lands = tokio::spawn(async move {
        let table = TableIdent::new(
            NamespaceIdent::new("memory_org_gamma".into()),
            "qa_log".into(),
        );
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(1500)
            && matches!(still.table_exists(&table).await, Ok(true))
        {
            _ = std::fs::create_dir_all(log.join("data"));
            _ = std::fs::write(log.join("data/late.parquet"), "xqgamma");
        }
    });
    delete(&store, "gamma").await.unwrap();
    lands.await.unwrap();
    nothing_left("gamma").await;

    // In a clear: the table made again is the org's from then on.
    *catalog.again.lock().unwrap() = Some(ns("delta"));
    let cleared = memstore::offboard::clear_org(&store, &owner, "delta", Some("delta")).await;
    cleared.done.unwrap();
    assert!(files_with(&folder("delta"), "xqdelta").is_empty());
    for table in catalog.list_tables(&ns("delta")).await.unwrap() {
        let loaded = catalog.load_table(&table).await;
        assert!(loaded.is_ok(), "{table:?}: {:?}", loaded.err());
    }
    let note = Episode::new("notes", b"xqsince note", &["*"]);
    let scope = Scope::org("delta").unwrap();
    store.commit(&scope, "alice", &[note], &[]).await.unwrap();

    // A namespace is never dropped with a table in it.
    catalog.drop_namespace(&ns("other")).await.unwrap_err();
    assert!(!files_with(&folder("other"), "xqother").is_empty());
    let read = Store::new(catalog.clone());
    let scope = Scope::org("other").unwrap();
    assert_eq!(read.current_episodes(&scope).await.unwrap().len(), 1);
    let copy = tempfile::tempdir().unwrap();
    let to = copy.path().join("copy");
    let copied = Command::new("cp")
        .arg("-R")
        .arg(dir.path())
        .arg(&to)
        .status();
    assert!(copied.unwrap().success());
    platform::local_dir(&to).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let (_, store) = filled(dir.path(), true, &["acme"]).await;
    let files = unloadable(dir.path(), "acme");
    let refused = format!("{:#}", delete(&store, "acme").await.unwrap_err());
    assert!(refused.contains("nothing of it was deleted"), "{refused}");
    assert!(files.iter().all(|p| p.exists()), "{files:?}");
}

/// A local directory where an org's table has lost its metadata file:
/// - it opens, and the other org's memory is there;
/// - the table is still the org's: a save that needs it is refused, and no empty table is made in its place;
/// - with the file back, the org's memory is read without opening the directory again;
/// - a delete of the org takes the table;
/// - an entry of a table whose namespace is gone goes only where the directory says the org was deleted, and its files
///   stay. For an org that is there, and for a system table, the directory doesn't open, and nothing is changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_table_is_never_made_anew_nor_dropped_for_an_org_that_is_there() {
    let owner = Actor {
        user: "owner@acme.com".into(),
        superuser: true,
        owner: true,
        ..Default::default()
    };
    let apply = async |store: &Store, change: Value| {
        let change = serde_json::from_value(change).unwrap();
        memstore::people::directory::apply(store, &owner, &change).await
    };
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    // Once what the store dropped before left running has let go of the directory: it may a moment after it answered.
    let open = async || {
        let up = Instant::now();
        loop {
            match platform::local_dir(dir).await {
                Err(e) if e.to_string().contains("is in use by another") => {
                    assert!(up.elapsed() < Duration::from_secs(10), "{e:#}");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                opened => break opened,
            }
        }
    };
    let on = |catalog| Store::new(catalog).with_index_base(dir.join("index").display().to_string());
    let note = |org: &str, said: &str| {
        let one = Episode::new("notes", format!("{said} note").as_bytes(), &["*"]);
        let fact = Fact::new("alice", "said", said).from_episodes(&[&one]);
        (Scope::org(org).unwrap(), one, fact)
    };
    let store = on(open().await.unwrap());
    store.ensure_scope(&Scope::Org).await.unwrap();
    for org in ["acme", "beta", "other"] {
        let make = json!({"op": "create_org", "org": org, "admin": "alice@acme.com"});
        apply(&store, make).await.unwrap();
        let (scope, one, fact) = note(org, &format!("xq{org}"));
        (store.commit(&scope, "alice", &[one], &[fact]).await).unwrap();
    }
    drop(store);
    let metadata = |table: &str| -> Vec<PathBuf> {
        let files = files_with_bytes(&dir.join("warehouse").join(table), b"");
        let of = |p: &PathBuf| p.to_string_lossy().ends_with(".metadata.json");
        files.into_iter().filter(of).collect()
    };
    let take = |table: &str| {
        let files = metadata(table).into_iter();
        let taken: Vec<_> = (files.map(|p| (p.clone(), std::fs::read(p).unwrap()))).collect();
        assert!(!taken.is_empty());
        taken
            .iter()
            .for_each(|(p, _)| std::fs::remove_file(p).unwrap());
        taken
    };
    let put_back = |files: Vec<(PathBuf, Vec<u8>)>| {
        files
            .into_iter()
            .for_each(|(p, b)| std::fs::write(p, b).unwrap());
    };
    let saved = || std::fs::read_to_string(dir.join("catalog.json")).unwrap();
    let count = async |store: &Store, org: &str| {
        let scope = Scope::org(org).unwrap();
        store.current_episodes(&scope).await.map(|e| e.len())
    };

    for table in ["facts", "episodes", "episode_retractions"] {
        let at = format!("memory_org_acme/{table}");
        let lost = take(&at);
        let store = on(open().await.unwrap());
        assert_eq!(count(&store, "other").await.unwrap(), 1, "{table}");
        let (scope, one, fact) = note("acme", "xqmeanwhile");
        let refused = store.commit(&scope, "alice", &[one], &[fact]).await;
        let refused = format!("{:#}", refused.unwrap_err());
        assert!(
            refused.contains(memstore::retry::TABLE_GONE),
            "{table}: {refused}"
        );
        assert!(metadata(&at).is_empty(), "{table}");
        put_back(lost);
        assert_eq!(count(&store, "acme").await.unwrap(), 1, "{table}");
    }

    // A delete takes one that is lost.
    take("memory_org_acme/facts");
    let store = on(open().await.unwrap());
    let gone = json!({"op": "delete_org", "org": "acme", "confirm": "acme"});
    apply(&store, gone).await.unwrap();
    assert!(!saved().contains("memory_org_acme"));
    drop(store);

    // A namespace gone from catalog.json, with its tables still there.
    let before = saved();
    let without = |org: &str, table: &str| {
        let ns = json!([format!("memory_org_{org}")]);
        let mut all: Value = serde_json::from_str(&before).unwrap();
        let spaces = all["namespaces"].as_array_mut().unwrap();
        spaces.retain(|n| n[0] != ns);
        let tables = all["tables"].as_array_mut().unwrap();
        tables.retain(|t| t["namespace"] != ns);
        let at = format!(
            "file://{}/warehouse/{table}/metadata/00000-a.metadata.json",
            dir.canonicalize().unwrap().display()
        );
        tables.push(json!({"namespace": ns, "name": "facts", "metadata_location": at}));
        std::fs::write(dir.join("catalog.json"), all.to_string()).unwrap();
    };
    let left = dir.join("warehouse/memory_org_acme/facts/data/left.parquet");
    std::fs::create_dir_all(left.parent().unwrap()).unwrap();
    std::fs::write(&left, "xqleft").unwrap();
    without("acme", "memory_org_acme/facts");
    let store = on(open().await.unwrap());
    assert!(!saved().contains("memory_org_acme"));
    assert!(left.exists());
    assert_eq!(count(&store, "beta").await.unwrap(), 1);
    drop(store);

    without("beta", "memory_org_beta/facts");
    let written = saved();
    let stops = format!("{:#}", open().await.unwrap_err());
    assert!(
        stops.contains("memory_org_beta.facts can't be opened"),
        "{stops}"
    );
    assert_eq!(saved(), written);

    std::fs::write(dir.join("catalog.json"), &before).unwrap();
    take("memory_system/directory");
    let stops = format!("{:#}", open().await.unwrap_err());
    assert!(
        stops.contains("memory_system.directory can't be opened"),
        "{stops}"
    );
    assert_eq!(saved(), before);
}

/// What a scope's extraction cost is kept between asks, and never answered once something of the scope was taken away:
/// the ask after a delete reads it again, though the kept one is moments old. One old enough to be read again answers
/// at once while that is done behind it, and the asks after have the new one.
#[tokio::test]
async fn a_kept_extraction_price_is_not_answered_past_a_delete() {
    if !crate::own_process("offboarding::a_kept_extraction_price_is_not_answered_past_a_delete") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    // An episode, and its extraction: one fact, for `usd`.
    let extracted = async |tag: &str, usd: f64| -> (String, memstore::FactId) {
        let ep = Episode::new("notes", tag.as_bytes(), &["*"]);
        let id = ep.episode_id.to_string();
        store.commit(&scope, "alice", &[ep], &[]).await.unwrap();
        let mut fact = Fact::new(&format!("project:{tag}"), "status", tag);
        fact.source_episodes = [id.as_str().into()].into();
        fact.quote = Some(tag.into());
        let read = memstore::Extraction {
            episode_id: id.clone(),
            extractor: "llm:test@v1".into(),
            facts: 1,
            tokens: Some((10, 1)),
            usd: Some(usd),
        };
        let of = fact.fact_id.clone();
        store
            .commit_extracted(&scope, "llm:test@v1", &[fact], &[read], &[], None)
            .await
            .unwrap();
        (id, of)
    };
    // The figure of a session whose one read served one fact: extracting it, at what a fact of the scope costs.
    let priced = async |kinds: &std::collections::BTreeMap<String, memstore::fact_reuse::Kind>| {
        let v = memstore::fact_reuse::session(&store, &scope, kinds)
            .await
            .unwrap();
        v["extraction_usd"].as_f64().unwrap()
    };
    // The same, as the tables have it now.
    let stored = async || {
        let spend = store.extraction_spend(&scope, 0).await.unwrap();
        spend.per_fact().unwrap()
    };
    let (served, fact) = extracted("xqpriceserved", 1.0).await;
    let (gone, _) = extracted("xqpricegone", 2.0).await;
    let from = memstore::now_micros();
    memstore::fact_reuse::note(&scope, "alice", "search", &[(fact, vec![served])]);
    let kinds = memstore::fact_reuse::of_session(&scope, "alice", from, memstore::now_micros());
    // Main's state built once here: a first build counts a loss of its own.
    store.pin(&scope, memstore::MAIN).await.unwrap();
    let before = priced(&kinds).await;
    assert_eq!(before, 1.5);

    // Kept: another extraction only adds, and the figure is the one read before it.
    extracted("xqpricelater", 6.0).await;
    assert_ne!(stored().await, before);
    assert_eq!(priced(&kinds).await, before, "read again at every ask");

    // An episode deleted: what was read before that answers no one.
    store
        .retract_episodes(&scope, "alice", &AclTarget::Episode(gone))
        .await
        .unwrap();
    let after = priced(&kinds).await;
    assert_ne!(after, before, "answered from before the delete");
    assert_eq!(after, stored().await);

    // From here a kept one is old enough at once: it answers, and the next one is read behind it.
    // SAFETY: this test runs in a process of its own (`own_process`), and awaits nothing meanwhile.
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "extraction_spend_secs=0") };
    extracted("xqpricelast", 11.0).await;
    let now = stored().await;
    assert_ne!(now, after);
    assert_eq!(priced(&kinds).await, after, "waited for the read");
    let t = Instant::now();
    while priced(&kinds).await != now {
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "never read again in the background"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whether the model is to wait before it writes a lesson, and how many it was asked for.
static LESSON_WAITS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LESSONS_ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The learning model's answer: every run is the same work, and its lesson says each run's made-up word.
fn lesson_said(prompt: &str) -> String {
    use std::sync::atomic::Ordering::SeqCst;
    if prompt.starts_with("You keep the map") {
        let of = |l: &str| Some((l.strip_prefix('T')?.split_once(": ")?.0).to_string());
        let runs = prompt.lines().filter_map(of);
        let assign: serde_json::Map<String, Value> = (runs.filter(|n| n.parse::<u32>().is_ok()))
            .map(|n| (format!("T{n}"), json!(["work", "do it"])))
            .collect();
        let map = json!({"work": {"description": "d", "situations": {"do it": {"when": "w"}}}});
        return json!({"map": map, "assign": assign}).to_string();
    }
    if !prompt.starts_with("You write advice") {
        return "{}".into();
    }
    LESSONS_ASKED.fetch_add(1, SeqCst);
    // Off the workers: what the forget waits for may be this one's.
    tokio::task::block_in_place(|| {
        let began = Instant::now();
        while LESSON_WAITS.load(SeqCst) {
            assert!(began.elapsed() < Duration::from_secs(60), "never let go");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let word = |w: &&str| w.starts_with("xqlesson");
    let words: std::collections::BTreeSet<&str> = prompt
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(word)
        .collect();
    let cites: Vec<String> = (1..=12).map(|n| format!("R{n}")).collect();
    let step = |w| {
        format!(
            "- [fact] the list is kept under {w} (because: the export reads it) (runs: {})\n",
            cites.join(", ")
        )
    };
    let steps: String = words.into_iter().map(step).collect();
    format!(
        "# Advice: do it\n\n## When\nw\n\n## Steps\n{steps}\n## Pitfalls\n\n## Triggers\n\n## Withhold when\n\n## Freshness\n\n## Verification\n\n## Evidence\n"
    )
}

/// A lesson being written from the team's sessions as one of its people is forgotten is never saved, and the next learn
/// writes it from the others'.
#[tokio::test(flavor = "multi_thread")]
async fn a_lesson_under_way_as_someone_is_forgotten_is_not_saved() {
    use std::sync::atomic::Ordering::SeqCst;
    if !crate::own_process("offboarding::a_lesson_under_way_as_someone_is_forgotten_is_not_saved") {
        return;
    }
    let url = crate::isolation::chat_stand_in(lesson_said).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_DECIDE", "off"),
            ("AMPUP_MEMORY_MODEL_CACHE", "off"),
            ("AMPUP_MEMORY_LLM", "openai"),
            ("AMPUP_MEMORY_LLM_URL", &*url),
            ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
            ("AMPUP_MEMORY_ADVICE_TRIALS", "off"),
            ("AMPUP_MEMORY_TEST", "hard_staleness_ms=1000"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    // The server that learns, and the one that takes the forget.
    let (store, other) = (Store::new(catalog.clone()), Store::new(catalog));
    let op = memstore::people::directory::Actor {
        user: "op".into(),
        superuser: true,
        ..Default::default()
    };
    let change = async |c: Value| {
        memstore::people::directory::apply(&other, &op, &serde_json::from_value(c).unwrap())
            .await
            .unwrap()
    };
    let people = ["alice@acme.com", "bob@acme.com", "carol@acme.com"];
    let invite = |u: &str| json!({"op": "invite", "org": "acme", "members": [{"user": u}]});
    change(json!({"op": "create_org", "org": "acme", "admin": people[0]})).await;
    change(invite(people[1])).await;
    change(invite(people[2])).await;
    change(json!({"op": "set_settings", "org": "acme",
                  "settings": {"advice_evidence": 0, "advice_learn_people": 2}}))
    .await;
    let scope = Scope::org("acme").unwrap();
    store.ensure_scope(&scope).await.unwrap();
    let ran = async |who: &str, word: &str| {
        let run = |n| {
            json!({"task": format!("rank accounts {word} {n}"), "trace": format!("read {word}"),
                   "outcome": "done", "reward": 1, "reason": "checked"})
        };
        let runs: Vec<Value> = (0..4).map(run).collect();
        let who = memstore::Principal::new(who, &[]);
        let now = memstore::forgets::Begun::At(memstore::now_micros());
        let load = memstore::runs::load(&other, &scope, Some(&who), &[], &runs);
        memstore::log_org::since(Some(now), load).await.unwrap();
    };
    for (who, word) in people.iter().zip(["xqlessona", "xqlessonb", "xqlessonc"]) {
        ran(who, word).await;
    }
    let cx = memstore::extract::Extractor::advice_from_env()
        .unwrap()
        .unwrap();
    let pass = || memstore::advice::Pass {
        rewrite: ["work/do-it".to_string()].into(),
        ..Default::default()
    };
    let everyone = ["*".to_string()];
    let learn =
        async || memstore::advice::learn_with(&store, &scope, &cx, &everyone, 1, &pass()).await;
    let lesson = async || {
        let who = memstore::Principal::new(people[0], &[]);
        let now = Store::new(store.catalog());
        let found = now.document(&scope, &who, "advice/work/do-it", None).await;
        found
            .unwrap()
            .map(|(_, _, b)| String::from_utf8(b).unwrap())
            .unwrap_or_default()
    };
    LESSON_WAITS.store(true, SeqCst);
    let forgotten = async {
        let began = Instant::now();
        while LESSONS_ASKED.load(SeqCst) == 0 {
            assert!(began.elapsed() < Duration::from_secs(60), "never asked");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        memstore::offboard::forget_user(&other, &op, people[2], Some("acme"))
            .await
            .unwrap();
        LESSON_WAITS.store(false, SeqCst);
    };
    let (learned, ()) = tokio::join!(learn(), forgotten);
    assert_eq!(lesson().await, "", "saved all the same");
    let left = files_with(dir.path(), "xqlessonc");
    assert!(left.is_empty(), "kept: {left:?}");
    assert!(learned.is_err(), "said to be learned");

    learn().await.unwrap();
    let said = lesson().await;
    assert!(
        said.contains("xqlessona") && said.contains("xqlessonb"),
        "{said}"
    );
    assert!(!said.contains("xqlessonc"), "{said}");
}

/// Whether the model is to wait before it says what people said alike, and how often it was asked.
static SHARE_WAITS: AtomicBool = AtomicBool::new(false);
static SHARES_ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const SHARED_NOTE: &str = "Get approval before you push to production.";
const SHARED_FACT: &str = "Run `make test-all` to run the tests.";
const MERGED_RULE: &str = "Get approval first before you push to production.";

/// The model's answer to each pass over what people said: that all of it says the same.
fn share_said(prompt: &str) -> String {
    let all: Vec<usize> = prompt
        .lines()
        .filter_map(|l| l.strip_prefix('[')?.split_once(']')?.0.parse().ok())
        .collect();
    let said = if prompt.starts_with("Below are notes people asked an AI assistant to remember") {
        json!({"shared": [{"text": SHARED_NOTE, "notes": all, "for": "team"}]})
    } else if prompt.starts_with("Below are facts about the organization's own things") {
        json!({"shared": [{"text": SHARED_FACT, "notes": all}]})
    } else if prompt.starts_with("Below are the rules a team's AI agents are handed") {
        json!({"rules": [{"text": MERGED_RULE, "replaces": ["S1", "S2"], "notes": all}]})
    } else {
        return "{}".into();
    };
    SHARES_ASKED.fetch_add(1, Ordering::SeqCst);
    tokio::task::block_in_place(|| {
        let began = Instant::now();
        while SHARE_WAITS.load(Ordering::SeqCst) {
            assert!(began.elapsed() < Duration::from_secs(60), "never let go");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    said.to_string()
}

/// What enough people said is not written for their team where one of them is forgotten while the model reads it: a
/// note, a fact of their own memories, a rule said in other words. Once another says it too, the next pass writes it.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_being_shared_as_someone_is_forgotten_is_not() {
    if !crate::own_process("offboarding::what_is_being_shared_as_someone_is_forgotten_is_not") {
        return;
    }
    let url = crate::isolation::chat_stand_in(share_said).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_DECIDE", "off"),
            ("AMPUP_MEMORY_MODEL_CACHE", "off"),
            ("AMPUP_MEMORY_LLM", "openai"),
            ("AMPUP_MEMORY_LLM_URL", &*url),
            ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
            ("AMPUP_MEMORY_TEST", "hard_staleness_ms=1000"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    // The server that shares, and the one that takes the forget.
    let (store, other) = (Store::new(catalog.clone()), Store::new(catalog));
    let op = Actor {
        user: "op".into(),
        superuser: true,
        ..Default::default()
    };
    let change = async |c: Value| {
        memstore::people::directory::apply(&other, &op, &serde_json::from_value(c).unwrap())
            .await
            .unwrap()
    };
    let ex = memstore::extract::Extractor::from_env().unwrap().unwrap();
    for (what, sentence) in [
        ("notes", SHARED_NOTE),
        ("facts", SHARED_FACT),
        ("rules", MERGED_RULE),
    ] {
        let people = ["ana", "ben", "cy"].map(|u| format!("{u}@{what}.com"));
        change(json!({"op": "create_org", "org": what, "admin": people[0]})).await;
        change(json!({"op": "invite", "org": what,
                      "members": [{"user": people[1]}, {"user": people[2]}]}))
        .await;
        change(json!({"op": "set_settings", "org": what, "settings": {"share_facts": true, "share_people": 2}})).await;
        let scope = Scope::org(what).unwrap();
        other.ensure_scope(&scope).await.unwrap();
        let schema = json!({"name": "eng", "types": {"repo": {"org_knowledge": true,
            "predicates": {"command": {"type": "text", "card": "many", "share": true}}}}});
        let schema = serde_json::from_value(schema).unwrap();
        let set = other.set_schema(&scope, "main", "test", &schema, false);
        set.await.unwrap();
        if what == "rules" {
            for rule in [
                SHARED_NOTE,
                "Before you push to production get approval first.",
            ] {
                let shared = "mcp:remember_memory:memstore:shared";
                let e = Episode::sourced(shared, rule.as_bytes(), &["*"]);
                other.commit(&scope, "server", &[e], &[]).await.unwrap();
            }
        }
        let say = async |user: &str| {
            let theirs = [format!("user:{user}")];
            let theirs = [theirs[0].as_str()];
            let (ep, facts) = match what {
                "facts" => {
                    let source = format!("mcp:remember_memory:{user}:memstore:session:s-{user}");
                    let said = "`make test-all` runs the tests";
                    let ep = Episode::sourced(&source, said.as_bytes(), &theirs)
                        .with_about(&["repo:acme/api"]);
                    let fact = Fact::new("repo:acme/api", "command", said).from_episodes(&[&ep]);
                    (ep, vec![fact])
                }
                _ => {
                    let source = format!("mcp:remember_memory:{user}:{}", memstore::keep::SOURCE);
                    let said = "First get approval before you push to production";
                    (Episode::sourced(&source, said.as_bytes(), &theirs), vec![])
                }
            };
            other.commit(&scope, "server", &[ep], &facts).await.unwrap();
        };
        let pass = async || match what {
            "notes" => {
                let share = memstore::keep::share(&store, &scope, &ex);
                store.drawing(&scope, share).await.map(|_| ())
            }
            "facts" => {
                let share = memstore::facts_share::share(&store, &scope, &ex);
                store.drawing(&scope, share).await.map(|_| ())
            }
            _ => {
                let now = memstore::now_micros();
                let step = memstore::dream_rules::step(&store, &scope, &ex, now, None);
                store.drawing(&scope, step).await.map(|_| ())
            }
        };
        say(&people[0]).await;
        say(&people[1]).await;
        // The sharing server reads all of it.
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let asked = SHARES_ASKED.load(Ordering::SeqCst);
        SHARE_WAITS.store(true, Ordering::SeqCst);
        let forgotten = async {
            let began = Instant::now();
            while SHARES_ASKED.load(Ordering::SeqCst) == asked {
                assert!(
                    began.elapsed() < Duration::from_secs(60),
                    "{what}: never asked"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            memstore::offboard::forget_user(&other, &op, &people[1], Some(what))
                .await
                .unwrap();
            SHARE_WAITS.store(false, Ordering::SeqCst);
        };
        let (_, ()) = tokio::join!(pass(), forgotten);
        let kept = files_with(dir.path(), sentence);
        assert!(kept.is_empty(), "{what}: written all the same: {kept:?}");

        say(&people[2]).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        pass().await.unwrap();
        let kept = files_with(dir.path(), sentence);
        assert!(!kept.is_empty(), "{what}: never written again");
    }
}

/// Whether the model is to wait before it writes a skill, and how often it was asked for one.
static SKILL_WAITS: AtomicBool = AtomicBool::new(false);
static SKILLS_ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The compile model's answer: one skill, from every source it is shown, that says each one's made-up word.
fn skill_said(prompt: &str) -> String {
    let Some(at) = prompt.rfind("New sources follow") else {
        return "{}".into();
    };
    SKILLS_ASKED.fetch_add(1, Ordering::SeqCst);
    tokio::task::block_in_place(|| {
        let began = Instant::now();
        while SKILL_WAITS.load(Ordering::SeqCst) {
            assert!(began.elapsed() < Duration::from_secs(60), "never let go");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let said: std::collections::BTreeSet<&str> = prompt[at..]
        .split(|c: char| !c.is_ascii_alphanumeric())
        .collect();
    let of = |p: &str| -> Vec<&str> { said.iter().filter(|w| w.starts_with(p)).copied().collect() };
    let sources: Vec<&str> = of("SRC").into_iter().filter(|s| s.len() > 3).collect();
    json!({"skills": [{"slug": "keep-the-list", "title": "Keep the list", "when": "the list is asked for",
                       "steps": of("xqskill"), "if": [], "sources": sources}]})
    .to_string()
}

/// A skill being compiled as one of its sources is forgotten, with the person who wrote it or alone, is never saved,
/// and the next compile writes it from the others.
#[tokio::test(flavor = "multi_thread")]
async fn a_skill_under_way_as_a_source_is_forgotten_is_not_saved() {
    if !crate::own_process("offboarding::a_skill_under_way_as_a_source_is_forgotten_is_not_saved") {
        return;
    }
    let url = crate::isolation::chat_stand_in(skill_said).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_MODEL_CACHE", "off"),
            ("AMPUP_MEMORY_LLM", "openai"),
            ("AMPUP_MEMORY_LLM_URL", &*url),
            ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
            ("AMPUP_MEMORY_TEST", "hard_staleness_ms=1000"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    // The server that compiles, and the one that takes the forget.
    let (store, other) = (Store::new(catalog.clone()), Store::new(catalog));
    let op = Actor {
        user: "op".into(),
        superuser: true,
        ..Default::default()
    };
    let change = async |c: Value| {
        memstore::people::directory::apply(&other, &op, &serde_json::from_value(c).unwrap())
            .await
            .unwrap()
    };
    let cx = memstore::extract::Extractor::compile_from_env()
        .unwrap()
        .unwrap();
    for what in ["person", "note"] {
        let [ana, ben] = ["ana", "ben"].map(|u| format!("{u}@{what}.com"));
        change(json!({"op": "create_org", "org": what, "admin": ana})).await;
        change(json!({"op": "invite", "org": what, "members": [{"user": ben}]})).await;
        let scope = Scope::org(what).unwrap();
        other.ensure_scope(&scope).await.unwrap();
        let note = |user: &str, word: &str| {
            let said = format!("The list is kept under {word}.");
            let source = format!("mcp:remember_memory:{user}:notes");
            Episode::sourced(&source, said.as_bytes(), &["*"])
        };
        let notes = [note(&ana, "xqskilla"), note(&ben, "xqskillb")];
        other.commit(&scope, "server", &notes, &[]).await.unwrap();
        // The compiling server reads both.
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let sources = ["mcp:remember_memory:".to_string()];
        let compile = || memstore::compile::run(&store, &scope, "main", &sources, &cx, 10);
        let skill = async || {
            let who = memstore::Principal::new(&ana, &[]);
            let now = Store::new(store.catalog());
            let found = now.document(&scope, &who, "skills/keep-the-list", None);
            let found = found.await.unwrap().map(|(_, _, b)| b);
            String::from_utf8(found.unwrap_or_default()).unwrap()
        };
        let asked = SKILLS_ASKED.load(Ordering::SeqCst);
        SKILL_WAITS.store(true, Ordering::SeqCst);
        let forgotten = async {
            let began = Instant::now();
            while SKILLS_ASKED.load(Ordering::SeqCst) == asked {
                assert!(began.elapsed() < Duration::from_secs(60), "never asked");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if what == "person" {
                let forget = memstore::offboard::forget_user(&other, &op, &ben, Some(what));
                forget.await.unwrap();
            } else {
                let theirs = |s: &str| memstore::remembered_by(s, &ben);
                let forget = other.forget(&scope, &ben, &notes[1].episode_id, theirs);
                assert!(forget.await.unwrap(), "not forgotten");
            }
            SKILL_WAITS.store(false, Ordering::SeqCst);
        };
        let (compiled, ()) = tokio::join!(compile(), forgotten);
        assert_eq!(skill().await, "", "{what}: saved all the same");
        assert!(compiled.is_err(), "{what}: said to be compiled");

        tokio::time::sleep(Duration::from_millis(1_100)).await;
        compile().await.unwrap();
        let said = skill().await;
        assert!(said.contains("xqskilla"), "{what}: never written: {said}");
        assert!(!said.contains("xqskillb"), "{what}: {said}");
    }
}

/// Whether the model is to wait before it drafts a type, and how often it was asked for one.
static DRAFT_WAITS: AtomicBool = AtomicBool::new(false);
static DRAFTS_ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The model's draft of a schema's additions: one type, described in the made-up words of every text it is shown.
fn draft_said(prompt: &str) -> String {
    if !prompt.starts_with("A memory stores facts typed by a schema") {
        return "{}".into();
    }
    DRAFTS_ASKED.fetch_add(1, Ordering::SeqCst);
    tokio::task::block_in_place(|| {
        let began = Instant::now();
        while DRAFT_WAITS.load(Ordering::SeqCst) {
            assert!(began.elapsed() < Duration::from_secs(60), "never let go");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let said: std::collections::BTreeSet<&str> = prompt
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.starts_with("xqgrow"))
        .collect();
    let said = said.into_iter().collect::<Vec<_>>().join(" ");
    json!({"types": {"gadget": {"description": said,
        "predicates": {"size": {"type": "string", "card": "one", "description": "how big it is"}}}}})
    .to_string()
}

/// What a schema is to grow by, drafted from texts one of which is forgotten meanwhile, with the person who wrote it
/// or alone, is never set, and the next pass drafts it from the others.
#[tokio::test(flavor = "multi_thread")]
async fn a_schema_grown_from_a_text_as_it_is_forgotten_is_not_set() {
    if !crate::own_process("offboarding::a_schema_grown_from_a_text_as_it_is_forgotten_is_not_set")
    {
        return;
    }
    let url = crate::isolation::chat_stand_in(draft_said).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_MODEL_CACHE", "off"),
            ("AMPUP_MEMORY_LLM", "openai"),
            ("AMPUP_MEMORY_LLM_URL", &*url),
            ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
            ("AMPUP_MEMORY_TEST", "hard_staleness_ms=1000"),
        ] {
            std::env::set_var(k, v);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    // The server that drafts, and the one that takes the forget.
    let (store, other) = (Store::new(catalog.clone()), Store::new(catalog));
    let op = Actor {
        user: "op".into(),
        superuser: true,
        ..Default::default()
    };
    let change = async |c: Value| {
        memstore::people::directory::apply(&other, &op, &serde_json::from_value(c).unwrap())
            .await
            .unwrap()
    };
    let ex = memstore::extract::Extractor::from_env().unwrap().unwrap();
    for what in ["person", "note"] {
        let [ana, ben] = ["ana", "ben"].map(|u| format!("{u}@{what}.com"));
        change(json!({"op": "create_org", "org": what, "admin": ana})).await;
        change(json!({"op": "invite", "org": what, "members": [{"user": ben}]})).await;
        change(json!({"op": "set_settings", "org": what, "settings": {"schema_growth": true}}))
            .await;
        let scope = Scope::org(what).unwrap();
        other.ensure_scope(&scope).await.unwrap();
        let schema = json!({"name": "eng", "mode": "strict",
            "types": {"repo": {"predicates": {"command": {"type": "text"}}}}});
        let schema = serde_json::from_value(schema).unwrap();
        let set = other.set_schema(&scope, "main", "test", &schema, false);
        set.await.unwrap();
        let note = |user: &str, word: &str| {
            let said = format!("The gadget is as big as {word}.");
            let source = format!("mcp:remember_memory:{user}:notes");
            Episode::sourced(&source, said.as_bytes(), &["*"])
        };
        let mut notes: Vec<Episode> = ["xqgrowa", "xqgrowc", "xqgrowd"]
            .map(|w| note(&ana, w))
            .into();
        notes.insert(0, note(&ben, "xqgrowb"));
        other.commit(&scope, "server", &notes, &[]).await.unwrap();
        // The drafting server reads all of them.
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let met: Vec<_> = notes
            .iter()
            .filter_map(|e| memstore::schema_growth::Miss::new(&e.episode_id, "gadget", "size"))
            .collect();
        let grow = async |met: &[memstore::schema_growth::Miss]| {
            memstore::schema_growth::grow(&store, &scope, &ex, met).await;
        };
        let set = async || {
            let now = Store::new(store.catalog());
            let schema = now.schema(&scope, "main").await.unwrap().unwrap();
            serde_json::to_string(&*schema).unwrap()
        };
        let asked = DRAFTS_ASKED.load(Ordering::SeqCst);
        DRAFT_WAITS.store(true, Ordering::SeqCst);
        let forgotten = async {
            let began = Instant::now();
            while DRAFTS_ASKED.load(Ordering::SeqCst) == asked {
                assert!(began.elapsed() < Duration::from_secs(60), "never asked");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if what == "person" {
                let forget = memstore::offboard::forget_user(&other, &op, &ben, Some(what));
                forget.await.unwrap();
            } else {
                let theirs = |s: &str| memstore::remembered_by(s, &ben);
                let forget = other.forget(&scope, &ben, &notes[0].episode_id, theirs);
                assert!(forget.await.unwrap(), "not forgotten");
            }
            DRAFT_WAITS.store(false, Ordering::SeqCst);
        };
        tokio::join!(grow(&met), forgotten);
        let said = set().await;
        assert!(!said.contains("gadget"), "{what}: set all the same: {said}");

        tokio::time::sleep(Duration::from_millis(1_100)).await;
        grow(&[]).await;
        let said = set().await;
        assert!(said.contains("xqgrowa"), "{what}: never set: {said}");
        assert!(!said.contains("xqgrowb"), "{what}: {said}");
    }
}
