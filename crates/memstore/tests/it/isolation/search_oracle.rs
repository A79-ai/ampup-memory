//! An oracle for search: generated histories of people remembering notes (for themselves or for everyone in
//! the org) and forgetting them, across two orgs, run against a real server and against a model that is
//! nothing but a list of notes: who wrote each, in which org, for whom, and whether it was forgotten. After
//! every step each person searches each org by every read path the Studio's Playground and Facts pages use,
//! and must get back exactly the notes the model says are theirs to read.
//!
//! The law: a search returns a note only to someone in its org who may read it (its author, or everyone when
//! it was remembered for the team), never once it was forgotten, and only its author forgets it. It also
//! returns every note it should: a search that answers nothing passes no law.
//!
//! A failure prints its seed and the history up to the step that broke. Run one again with
//! `AMPUP_MEMORY_TEST_ORACLE_SEED=<seed>` (and `AMPUP_MEMORY_TEST_ORACLE_STEPS=<n>` for a longer walk).
//! Facts drawn from a note (committed as extraction commits them, citing the note) follow their note: read by
//! whoever reads it, gone when it is forgotten. The paths that answer with the facts themselves ([`FACTS`]) must
//! give each one to its readers; a search of everything answers with the note a fact cites, not the fact, so there
//! a fact is only never given to someone who can't read its note.
//!
//! Not covered: teams, ranking, facts citing several notes, and people joining or leaving mid-walk.

use std::collections::BTreeMap;

use super::join_oracle::{Rng, start};
use super::*;

const ORGS: [&str; 2] = ["acme", "beta"];
/// Each org's admin first; then two more of acme, one of both orgs, one more of beta, and one of neither.
const PEOPLE: [&str; 7] = [
    "ann@acme.com",
    "bea@beta.com",
    "cat@acme.com",
    "dan@acme.com",
    "eve@x.com",
    "fay@beta.com",
    "sam@x.com",
];
/// Who is in which org, for the whole walk.
const IN: [[bool; 2]; 7] = [
    [true, false],
    [false, true],
    [true, false],
    [true, false],
    [true, true],
    [false, true],
    [false, false],
];
/// A word every note holds: one search for it reaches them all.
const COMMON: &str = "xqoracle";
/// The read paths ([`read`]) that answer with the facts themselves, so must give a reader every fact they may read.
const FACTS: [&str; 2] = ["search (facts)", "list_facts"];

struct Note {
    author: usize,
    org: usize,
    /// Remembered for everyone in the org, not the author alone.
    team: bool,
    forgotten: bool,
    /// A word only this note holds.
    tag: String,
    /// The episode the server answered with: the handle a forget names.
    episode: String,
}

/// A fact drawn from a note: read by whoever reads the note, for as long as they do.
struct Drawn {
    note: usize,
    tag: String,
}

impl Note {
    fn read_by(&self, person: usize, org: usize) -> bool {
        self.org == org
            && !self.forgotten
            && IN[person][org]
            && (self.team || self.author == person)
    }
}

#[derive(Clone, Copy)]
enum Step {
    Remember {
        author: usize,
        org: usize,
        team: bool,
    },
    /// `actor` forgets note `note` (an index into the notes so far), asking through `via`: the note's own org
    /// or the other one.
    Forget {
        actor: usize,
        note: usize,
        via: usize,
    },
    /// A fact is drawn from note `note`, as extraction would: committed to the note's org, citing its episode.
    Extract { note: usize },
}

fn told(step: &Step, notes: &[Note]) -> String {
    match *step {
        Step::Remember { author, org, team } => format!(
            "{} remembers a note in {} for {}",
            PEOPLE[author],
            ORGS[org],
            if team { "the team" } else { "themselves" }
        ),
        Step::Forget { actor, note, via } => format!(
            "{} forgets {} ({}'s, in {}) through {}",
            PEOPLE[actor],
            notes[note].tag,
            PEOPLE[notes[note].author],
            ORGS[notes[note].org],
            ORGS[via]
        ),
        Step::Extract { note } => format!(
            "a fact is drawn from {} ({}'s, in {})",
            notes[note].tag, PEOPLE[notes[note].author], ORGS[notes[note].org]
        ),
    }
}

/// The next step: a forget names a note that exists, so a step is drawn knowing how many there are.
fn next(r: &mut Rng, notes: &[Note]) -> Step {
    if notes.is_empty() || r.below(5) < 3 {
        // Three in four are by someone in the org: a walk of refusals writes nothing to search.
        let org = r.below(ORGS.len());
        let mut author = r.below(PEOPLE.len());
        while !IN[author][org] && r.below(4) > 0 {
            author = r.below(PEOPLE.len());
        }
        return Step::Remember {
            author,
            org,
            team: r.below(2) == 0,
        };
    }
    let note = r.below(notes.len());
    if r.below(3) == 0 {
        return Step::Extract { note };
    }
    // Half the forgets are the author's own, through the note's org: the rest are someone else's, or through
    // the other org, and must change nothing.
    let actor = if r.below(2) == 0 {
        notes[note].author
    } else {
        r.below(PEOPLE.len())
    };
    let via = if r.below(4) > 0 {
        notes[note].org
    } else {
        r.below(ORGS.len())
    };
    Step::Forget { actor, note, via }
}

/// Every way a person reads an org's notes: the answers, each named. `None` when the org refuses them.
async fn read(s: &str, org: &str, bearer: &str) -> Option<Vec<(&'static str, String)>> {
    let sel = format!("?org={org}");
    let mut out = vec![];
    for (name, tool, args) in [
        // The Playground's Search, as the Studio calls it and as an agent does.
        (
            "search_memory (json)",
            "search_memory",
            json!({"query": COMMON, "k": 50, "format": "json"}),
        ),
        (
            "search_memory",
            "search_memory",
            json!({"query": COMMON, "k": 50}),
        ),
        // The Facts page.
        ("list_facts", "list_facts", json!({"limit": 200})),
    ] {
        let (status, body) = mcp_call(s, &sel, bearer, tool, args).await;
        if status == 403 {
            return None;
        }
        assert_eq!(status, 200, "{name} in {org}: {body}");
        out.push((name, body));
    }
    let (status, body) = post(
        &format!("{s}/query{sel}"),
        bearer,
        &json!({"data": [[0, {"find": "passages", "text": COMMON, "limit": 200}]]}),
    )
    .await;
    if status == 403 {
        return None;
    }
    assert_eq!(status, 200, "passages in {org}: {body}");
    out.push(("passages", body));
    // A search of the facts alone, as the Studio's inspector runs it.
    let (status, body) = post(
        &format!("{s}/search{sel}"),
        bearer,
        &json!({"data": [[0, COMMON, 50]]}),
    )
    .await;
    if status == 403 {
        return None;
    }
    assert_eq!(status, 200, "search (facts) in {org}: {body}");
    out.push(("search (facts)", body));
    Some(out)
}

async fn walk(seed: u64, steps: usize) {
    let (_dir, store, issuer, s) = start().await;
    let s = s.as_str();
    for (o, org) in ORGS.iter().enumerate() {
        admin(
            s,
            json!({"op": "create_org", "org": org, "admin": PEOPLE[o]}),
        )
        .await;
        let members: Vec<Value> = (0..PEOPLE.len())
            .filter(|p| IN[*p][o] && *p != o)
            .map(|p| json!({"user": PEOPLE[p]}))
            .collect();
        admin(s, json!({"op": "invite", "org": org, "members": members})).await;
    }
    let tokens: Vec<String> = PEOPLE.iter().map(|p| id_token(&issuer, p)).collect();

    let mut r = Rng(seed);
    let mut notes: Vec<Note> = vec![];
    let mut facts: Vec<Drawn> = vec![];
    let mut history: Vec<String> = vec![];
    // How many of each step the model took and refused, and how many reads after a committed fact were asked
    // again before they agreed with the model.
    let mut done: BTreeMap<(&str, bool), usize> = BTreeMap::new();
    let mut late = 0;
    for i in 0..steps {
        let step = next(&mut r, &notes);
        history.push(format!("  {i:>3}. {}", told(&step, &notes)));
        let told = || {
            format!(
                "seed {seed}, step {i}; AMPUP_MEMORY_TEST_ORACLE_SEED={seed} runs it again:\n{}",
                history.join("\n")
            )
        };
        match step {
            Step::Remember { author, org, team } => {
                let tag = format!("xqn{:03}", notes.len());
                let (status, body) = mcp_call(
                    s,
                    &format!("?org={}", ORGS[org]),
                    &tokens[author],
                    "remember_memory",
                    json!({"source": "notes", "body": format!("{COMMON} {tag} is note number {} of this walk", notes.len()),
                           "for": if team { "team" } else { "me" }}),
                )
                .await;
                let takes = IN[author][org];
                *done.entry(("remember", takes)).or_default() += 1;
                let (text, is_error) = tool_text(&body);
                assert_eq!(
                    status == 200 && !is_error,
                    takes,
                    "remembering, which the model {}: {status} {body}\n{}",
                    if takes { "takes" } else { "refuses" },
                    told()
                );
                if takes {
                    let episode = text
                        .split("episode ")
                        .nth(1)
                        .and_then(|t| t.split(',').next())
                        .unwrap_or_else(|| panic!("no episode id in {text:?}\n{}", told()))
                        .to_string();
                    notes.push(Note {
                        author,
                        org,
                        team,
                        forgotten: false,
                        tag,
                        episode,
                    });
                }
            }
            Step::Forget { actor, note, via } => {
                let (status, body) = mcp_call(
                    s,
                    &format!("?org={}", ORGS[via]),
                    &tokens[actor],
                    "forget_memory",
                    json!({"episode_id": notes[note].episode}),
                )
                .await;
                // Its author's alone, asked where it was remembered (and where they still are).
                let takes = actor == notes[note].author && via == notes[note].org;
                *done.entry(("forget", takes)).or_default() += 1;
                let (_, is_error) = tool_text(&body);
                assert_eq!(
                    status == 200 && !is_error,
                    takes,
                    "forgetting, which the model {}: {status} {body}\n{}",
                    if takes { "takes" } else { "refuses" },
                    told()
                );
                if takes {
                    notes[note].forgotten = true;
                }
            }
            Step::Extract { note } => {
                let tag = format!("xqf{:03}", facts.len());
                let mut f = Fact::new(&format!("deal:{tag}"), "owner", &format!("{COMMON} {tag}"));
                f.source_episodes = vec![notes[note].episode.as_str().into()].into();
                store
                    .commit(
                        &Scope::org(ORGS[notes[note].org]).unwrap(),
                        "test",
                        &[],
                        &[f],
                    )
                    .await
                    .unwrap_or_else(|e| panic!("committing a fact: {e:#}\n{}", told()));
                *done.entry(("extract", true)).or_default() += 1;
                facts.push(Drawn { note, tag });
            }
        }

        // Each person, in each org, by each read path: exactly the notes the model says are theirs.
        for (p, person) in PEOPLE.iter().enumerate() {
            for (o, org) in ORGS.iter().enumerate() {
                let t = Instant::now();
                loop {
                    let wrong = match read(s, org, &tokens[p]).await {
                        None if IN[p][o] => Some(format!("{org} refuses its member {person}")),
                        None => None,
                        Some(_) if !IN[p][o] => Some(format!("{org} answers {person}, who isn't in it")),
                        Some(answers) => answers.iter().find_map(|(path, body)| {
                            let note = notes.iter().find_map(|n| {
                                let (reads, may) = (body.contains(&n.tag), n.read_by(p, o));
                                (reads != may).then_some((reads, n.tag.as_str(), n, may))
                            });
                            // A fact is never given to someone who can't read its note, by any path; it is
                            // given to those who can by the paths that answer with the facts themselves.
                            let fact = || {
                                facts.iter().find_map(|f| {
                                    let n = &notes[f.note];
                                    let (reads, may) = (body.contains(&f.tag), n.read_by(p, o));
                                    (reads != may && (reads || FACTS.contains(path)))
                                        .then_some((reads, f.tag.as_str(), n, may))
                                })
                            };
                            note.or_else(fact).map(|(reads, tag, n, may)| {
                                format!(
                                    "{path} in {org} {} {person} {tag} ({}'s note {}, in {}, for {}{}), which the model says they {}",
                                    if reads { "gives" } else { "doesn't give" },
                                    PEOPLE[n.author],
                                    n.tag,
                                    ORGS[n.org],
                                    if n.team { "the team" } else { "themselves" },
                                    if n.forgotten { ", forgotten" } else { "" },
                                    if may { "read" } else { "don't" }
                                )
                            })
                        }),
                    };
                    let Some(wrong) = wrong else { break };
                    // A note remembered or forgotten through the server is read so at once: a search a moment
                    // after a forget that still gives the note is a failure, not a wait. Only a fact the walk
                    // commits itself, behind the server's back, takes the server a moment to pick up.
                    assert!(
                        matches!(step, Step::Extract { .. })
                            && t.elapsed() < Duration::from_secs(15),
                        "{wrong}\n{}",
                        told()
                    );
                    late += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        // The note this step touched, read by its id: its readers get its text, no one else a word of it.
        let touched = match step {
            Step::Remember { .. } => notes.len().checked_sub(1),
            Step::Forget { note, .. } => Some(note),
            Step::Extract { .. } => None,
        };
        if let Some(n) = touched.map(|n| &notes[n]) {
            for (p, person) in PEOPLE.iter().enumerate() {
                for (o, org) in ORGS.iter().enumerate() {
                    let (_, body) = mcp_call(
                        s,
                        &format!("?org={org}"),
                        &tokens[p],
                        "get_episode",
                        json!({"episode_id": n.episode}),
                    )
                    .await;
                    assert_eq!(
                        body.contains(&n.tag),
                        n.read_by(p, o),
                        "get_episode of {} in {org} as {person}: {body}\n{}",
                        n.tag,
                        told()
                    );
                }
            }
        }
    }
    let tally: Vec<String> = done
        .iter()
        .map(|((op, ok), n)| format!("{op} {} {n}", if *ok { "taken" } else { "refused" }))
        .collect();
    println!(
        "search oracle, seed {seed}: {}, {} notes, {} facts, {late} reads asked again after a fact was committed",
        tally.join(", "),
        notes.len(),
        facts.len()
    );
}

/// Every history of remembering and forgetting leaves each person's searches returning exactly the notes the
/// model says they may read.
#[tokio::test(flavor = "multi_thread")]
async fn search_returns_what_the_model_says_whatever_the_order() {
    let var = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
    let steps = var("AMPUP_MEMORY_TEST_ORACLE_STEPS").unwrap_or(60) as usize;
    let seeds = match var("AMPUP_MEMORY_TEST_ORACLE_SEED") {
        Some(s) => vec![s],
        None => vec![1, 2, 3],
    };
    for seed in seeds {
        walk(seed, steps).await;
    }
}
