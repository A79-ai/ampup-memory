//! A newer version retiring its older ones (`Store::supersede`: a connector sending a thread or a pull request
//! again) is made from main's last state rather than built in full. Whatever it makes, no reader may be served a
//! retired version afterwards: not its body, a fact only it supports, a passage of it, nor a count of it. Random
//! rounds of versions written by this store or by another on the same catalog (whose new version and retirement
//! land in one step here), retirements that leave a reader without a newer version, versions written again,
//! deletes, releases and unrelated notes, each checked against a model of what every reader may read. The debug
//! build's visibility oracle compares every state made from the last one with a full build of the same tables and
//! fails the read on any difference; the rounds that must be made so are checked to be, and those that must be
//! built in full to be. `AMPUP_MEMORY_TEST_SEED` replays a seed the failure printed.

use std::collections::{BTreeMap, BTreeSet};

use memstore::search::passages::{self, PassageFilter};
use memstore::{AclTarget, Episode, Fact, MAIN, Principal, Scope, Store};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};

enum Expect {
    Made,
    Lost,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Held {
    Current,
    Retired,
    Released,
    Deleted,
}

struct Version {
    source: String,
    tag: String,
    predicate: String,
    acl: Vec<String>,
    held: Held,
    episode: Episode,
    fact: Fact,
}

/// The ACLs a version is written under, widest last.
const ACLS: [&[&str]; 4] = [
    &["user:alice"],
    &["group:team"],
    &["group:team", "user:bob"],
    &["group:team", "user:alice", "user:bob"],
];

fn grants(acl: &[String], who: &str) -> bool {
    acl.iter().any(|a| match who {
        "alice" => a == "user:alice" || a == "group:team",
        "bob" => a == "user:bob",
        _ => a == "group:team",
    })
}

/// A new version of thread `k`, the `n`th written, with a fact only it supports.
fn new_version(n: &mut usize, k: usize, acl: &[&str], versions: &mut Vec<Version>) -> usize {
    *n += 1;
    let n = *n;
    let source = format!("slack:thread:xq{k}");
    let tag = format!("xqtag{k}v{n}");
    let episode = Episode::new(
        &source,
        format!("{tag} the thread as of version {n}").as_bytes(),
        acl,
    );
    let predicate = format!("said{n}");
    let fact = Fact::new(&format!("thread:xq{k}"), &predicate, "yes").from_episodes(&[&episode]);
    versions.push(Version {
        source,
        tag,
        predicate,
        acl: acl.iter().map(|a| a.to_string()).collect(),
        held: Held::Current,
        episode,
        fact,
    });
    versions.len() - 1
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retired_version_is_served_to_no_one_whether_its_state_was_made_or_built() {
    let seed: u64 = std::env::var("AMPUP_MEMORY_TEST_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(rand::random);
    eprintln!("retired_versions seed {seed} (AMPUP_MEMORY_TEST_SEED replays it)");
    let mut rng = StdRng::seed_from_u64(seed);
    let dir = tempfile::tempdir().unwrap();
    let catalog = memstore::platform::local_dir(dir.path()).await.unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    // Another server on the same catalog: what it writes reaches this store's state in one step.
    let other = Store::new(catalog);
    let scope = Scope::org("xqretire").unwrap();
    store.ensure_scope(&scope).await.unwrap();
    let readers: Vec<(&str, Principal)> = vec![
        ("alice", Principal::new("alice", &["team"])),
        ("bob", Principal::new("bob", &[])),
        ("carol", Principal::new("carol", &["team"])),
    ];
    let mut versions: Vec<Version> = vec![];
    let mut notes: Vec<(String, Vec<String>)> = vec![];
    let mut n = 0usize;
    // Three threads, each with a first version.
    for k in 0..3 {
        let acl = ACLS[rng.gen_range(1..ACLS.len())];
        let v = new_version(&mut n, k, acl, &mut versions);
        store
            .commit(
                &scope,
                "connector",
                std::slice::from_ref(&versions[v].episode),
                std::slice::from_ref(&versions[v].fact),
            )
            .await
            .unwrap();
    }
    passages::update(&store, &scope).await.unwrap();
    let first = store.fresh_visibility(&scope, MAIN).await.unwrap();
    let (mut full_at, mut removals) = (first.full_build_at(), first.removals);
    let (mut made, mut lost) = (0, 0);
    for round in 0..40 {
        let k = rng.gen_range(0..3);
        let source = format!("slack:thread:xq{k}");
        let writer = match rng.gen_bool(0.5) {
            true => &store,
            false => &other,
        };
        let op = rng.gen_range(0..10);
        // What this round's state must be: made from the last one with no full build since (`Made`), or built
        // in full and counting a loss (`Lost`); `None`: either.
        let expect: Option<Expect>;
        let what: String;
        match op {
            // A newer version every reader of the current ones reads, retiring them.
            0..=5 => {
                let narrower = op == 5;
                let readers_now: BTreeSet<String> = versions
                    .iter()
                    .filter(|v| v.source == source && v.held == Held::Current)
                    .flat_map(|v| v.acl.clone())
                    .collect();
                let acl: Vec<&str> = match narrower {
                    // Narrower than some current version: that version's readers lose it, a loss a build counts.
                    true => vec!["user:carol-only"],
                    false => {
                        let mut a: BTreeSet<&str> =
                            readers_now.iter().map(String::as_str).collect();
                        a.extend(ACLS[rng.gen_range(0..ACLS.len())]);
                        a.into_iter().collect()
                    }
                };
                let v = new_version(&mut n, k, &acl, &mut versions);
                writer
                    .commit(
                        &scope,
                        "connector",
                        std::slice::from_ref(&versions[v].episode),
                        std::slice::from_ref(&versions[v].fact),
                    )
                    .await
                    .unwrap();
                let keep = vec![versions[v].episode.episode_id.clone()];
                let retired = writer
                    .supersede(
                        &scope,
                        "connector",
                        &[AclTarget::SourceExcept {
                            source: source.clone(),
                            keep,
                        }],
                    )
                    .await
                    .unwrap();
                let mut expected: Vec<String> = vec![];
                // Whether a version retired had a reader the new one hasn't: a loss.
                let mut loses = false;
                let new_acl = versions[v].acl.clone();
                for (i, x) in versions.iter_mut().enumerate() {
                    if i != v && x.source == source && x.held == Held::Current {
                        x.held = Held::Retired;
                        expected.push(x.episode.episode_id.clone());
                        loses |= !x.acl.iter().all(|a| new_acl.contains(a));
                    }
                }
                let mut got = retired.clone();
                got.sort();
                expected.sort();
                assert_eq!(got, expected, "round {round}: retired");
                expect = match (loses, expected.is_empty()) {
                    (_, true) => None,
                    (true, false) => Some(Expect::Lost),
                    // Retired by this store, its states were made as it wrote; by the other, this store's next
                    // state takes the new version and its retirement in one step. Either is made from the last.
                    (false, false) => Some(Expect::Made),
                };
                what = format!(
                    "{} version of {source} by {}, retiring {}",
                    if narrower { "a narrower" } else { "a" },
                    if std::ptr::eq(writer, &store) {
                        "this store"
                    } else {
                        "the other"
                    },
                    expected.len()
                );
            }
            // A retired or released version written again: current again, until a newer one retires it.
            6 => {
                let back: Vec<usize> = (0..versions.len())
                    .filter(|&i| matches!(versions[i].held, Held::Retired | Held::Released))
                    .collect();
                let Some(&i) = back.choose(&mut rng) else {
                    continue;
                };
                writer
                    .commit(
                        &scope,
                        "connector",
                        std::slice::from_ref(&versions[i].episode),
                        std::slice::from_ref(&versions[i].fact),
                    )
                    .await
                    .unwrap();
                versions[i].held = Held::Current;
                expect = None;
                what = format!("{} written again", versions[i].tag);
            }
            // A delete, for good.
            7 => {
                let live: Vec<usize> = (0..versions.len())
                    .filter(|&i| versions[i].held != Held::Deleted)
                    .collect();
                let &i = live.choose(&mut rng).unwrap();
                writer
                    .retract_episodes(
                        &scope,
                        "connector",
                        &AclTarget::Episode(versions[i].episode.episode_id.clone()),
                    )
                    .await
                    .unwrap();
                // A version readers see or a replaced one deleted is a loss; a released one is gone already.
                expect = matches!(versions[i].held, Held::Current | Held::Retired)
                    .then_some(Expect::Lost);
                versions[i].held = Held::Deleted;
                what = format!("{} deleted", versions[i].tag);
            }
            // A release of the thread: every version of it gone until written again.
            8 => {
                writer
                    .retract_released(&scope, "connector", &source)
                    .await
                    .unwrap();
                for x in versions.iter_mut().filter(|x| x.source == source) {
                    if matches!(x.held, Held::Current | Held::Retired) {
                        x.held = Held::Released;
                    }
                }
                expect = None;
                what = format!("{source} released");
            }
            // A note of no document: only adds.
            _ => {
                n += 1;
                let acl = ACLS[rng.gen_range(0..ACLS.len())];
                let e = Episode::new(
                    &format!("note:xq{n}"),
                    format!("xqnote{n} unrelated").as_bytes(),
                    acl,
                );
                writer
                    .commit(&scope, "agent", std::slice::from_ref(&e), &[])
                    .await
                    .unwrap();
                notes.push((
                    e.episode_id.clone(),
                    acl.iter().map(|a| a.to_string()).collect(),
                ));
                expect = None;
                what = format!("note {n}");
            }
        }
        // The other store's facts as this store reads them now (its state's tables are read fresh below).
        store.invalidate(&scope.namespace(), memstore::FACTS);
        // The oracle fails this read when the state made differs from a build of the same tables.
        let vis = store
            .fresh_visibility(&scope, MAIN)
            .await
            .unwrap_or_else(|e| panic!("seed {seed} round {round} ({what}): {e:#}"));
        let (was_full_at, was_removals) = (full_at, removals);
        (full_at, removals) = (vis.full_build_at(), vis.removals);
        match expect {
            Some(Expect::Made) => {
                made += 1;
                assert!(
                    full_at == was_full_at && removals == was_removals,
                    "seed {seed} round {round} ({what}): built in full ({}) or counted a loss ({was_removals} -> {removals})",
                    full_at != was_full_at
                );
            }
            Some(Expect::Lost) => {
                lost += 1;
                assert!(
                    full_at != was_full_at && removals != was_removals,
                    "seed {seed} round {round} ({what}): no loss counted (built in full: {}, removals {was_removals} -> {removals})",
                    full_at != was_full_at
                );
            }
            None => {}
        }
        if round % 10 == 9 {
            passages::update(&store, &scope).await.unwrap();
        }
        let session = store.pin(&scope, MAIN).await.unwrap();
        for (name, who) in &readers {
            let facts: BTreeSet<String> = session
                .read(&store, who, None)
                .await
                .unwrap()
                .into_iter()
                .filter(|f| f.entity.starts_with("thread:xq"))
                .map(|f| f.predicate.to_string())
                .collect();
            let expected: BTreeSet<String> = versions
                .iter()
                .filter(|v| v.held == Held::Current && grants(&v.acl, name))
                .map(|v| v.predicate.clone())
                .collect();
            assert_eq!(
                facts, expected,
                "seed {seed} round {round} ({what}): {name}'s facts"
            );
            for v in &versions {
                let may = v.held == Held::Current && grants(&v.acl, name);
                assert_eq!(
                    session.can_read_episode(&v.episode.episode_id, who),
                    may,
                    "seed {seed} round {round} ({what}): {name} reads {} ({:?})",
                    v.tag,
                    v.held
                );
                if !may {
                    let found = passages::search(
                        &store,
                        &scope,
                        session.vis_arc(),
                        None,
                        who,
                        Some(&v.tag),
                        &[],
                        &PassageFilter::default(),
                        10,
                        memstore::search::Rank::now(),
                    )
                    .await
                    .unwrap();
                    assert!(
                        found
                            .iter()
                            .all(|h| h.passage.episode_id != v.episode.episode_id),
                        "seed {seed} round {round} ({what}): {name} finds a passage of {} ({:?})",
                        v.tag,
                        v.held
                    );
                }
            }
            let counted: usize = session.vis().episode_type_counts(who).values().sum();
            let readable = versions
                .iter()
                .filter(|v| v.held == Held::Current && grants(&v.acl, name))
                .count()
                + notes.iter().filter(|(_, acl)| grants(acl, name)).count();
            assert_eq!(
                counted, readable,
                "seed {seed} round {round} ({what}): {name}'s episode counts"
            );
        }
    }
    let by_state: BTreeMap<String, usize> = versions.iter().fold(BTreeMap::new(), |mut m, v| {
        *m.entry(format!("{:?}", v.held)).or_default() += 1;
        m
    });
    eprintln!(
        "retired_versions seed {seed}: {made} retirements made from the last state, {lost} losses built in full; \
         versions {by_state:?}"
    );
}
