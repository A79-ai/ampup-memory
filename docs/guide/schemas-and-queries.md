# Schemas, extraction and queries

## Schemas

A schema types a scope. It declares entity types, their attributes, each attribute's value type (`string`, `text`,
`enum`, `number`, `money`, `date`, `timestamp`, `bool`, or `ref` to another entity) and cardinality (`one`, the
default, where a newer value replaces the older; or `many`, where values accumulate).

- A `ref` may be marked `part_of` (a meeting is part of its deal): passage search treats passages about the part
  as about the whole.
- A `ref` may say how it reads each way, for a page that draws the schema: `label` from the type that holds it
  toward its target, a short lowercase verb phrase, and `inverse` from the target back, usually the holder's
  plural. Both are optional, at most 40 characters, and change nothing about writes or reads.

  ```json
  "objection": {"predicates": {
    "about": {"type": "ref", "to": ["deal", "account"], "label": "raised on", "inverse": "objections"}}}
  ```

  reads "objection raised on deal" from the objection and "deal: objections" from the deal.
- A `many` attribute may be marked `"list": true` when its values are held at once (the tools a customer uses).
- An `enum` with `values` is closed: a write must name one of them, and is stored as the value it names, ignoring
  case (`HIGH` is stored as `high`). `aliases` maps the other spellings sources write onto those values, so a
  CRM's own words land on the same ones instead of being refused. Without `values`, an enum is open and takes any
  value as written (an org's own pipeline stages).

  ```json
  "priority": {"type": "enum", "values": ["low", "medium", "high"],
               "aliases": {"normal": "medium", "urgent": "high", "none": "low"}}
  ```
- `guidance` lines tell agents how the domain's questions map onto the types; they appear in `query_memory`'s
  description.
- `metrics` name stored `count` queries an agent can run by name.
- Five ship built in: `sales`, `engineering`, `corpus`, `software_team` and `personal`
  (`crates/memstore/schemas/`). Any JSON file in the same shape works. `personal` is one person's own memory: `person:me` (the person whose memory it is) and the
  people they know, with their occupation, employer, home, relation to them, preferences, health, routines, goals,
  opinions, events and what they own, plus the places, organizations, projects and topics in their life, read from
  their AI assistants' chat histories (`chatgpt:`, `claude:`, `gemini:`, the person's own turns only), their notes
  (`file:`, and what their coding agents and devices remembered), what they pasted or uploaded in Studio, and what
  the apps they connected remembered once approved. Their profile, the retired notes dream's records and the repo instructions their
  coding tools imported are not read with it. On `serve --local`, its one caller sets it with
  `POST /admin {"op": "set_schema", "schema": "personal", "if_unset": true}`. A memory whose schema is an earlier
  built-in version, unchanged, moves to the newest at its first extraction after an upgrade.

```bash
ampup-memory schema list                                      # the built-in schemas
ampup-memory schema check my-schema.json                      # check a file, no catalog needed
ampup-memory schema set org:acme sales                        # a built-in name, or a file
ampup-memory schema set org:acme my-schema.json --branch try  # try it on a branch (made if new); main keeps its own
ampup-memory schema set org:acme my-schema.json --propose     # where entities have owners: stage it and propose it
ampup-memory schema set org:acme my-schema.json --dry-run     # every check a set would make; commit nothing
ampup-memory schema set org:acme my-schema.json --breaking    # a breaking change on main (raise `version` too)
ampup-memory schema get org:acme
ampup-memory schema set org ./my-schema.json --local ~/.ampup-memory   # a laptop store (server stopped)
```

A schema is committed through the ledger like any write. A scope without one stays untyped. Additive changes (new
types, predicates, enum values, an enum's `aliases`, a wider `ref`) apply in place. A change that would read stored
facts differently is breaking: on main it needs a higher `version` and `--breaking`. Closing an open enum (giving it
`values`) is breaking: facts already stored keep the value they were written with, and the set doesn't check them
against the new `values`, so look at what is stored before closing one.

A branch takes any change, a breaking one too; main's rules apply when it is merged. Where any entity in the scope
has an owner ([ownership](../design/ownership.md)), a schema change needs all of them, so main refuses it: `--propose`
stages it on a branch (`schema/<name>-v<version>`, or `--branch`) and proposes it, checked first as main would take
it (`--breaking` and a higher version for a breaking change). An owner approves it in the Studio's Review or with
`/admin` `review_proposal`, or an org admin does for all of them, and that publishes it to main. Over HTTP an org
admin sends `set_schema` with `"propose": true` (and `"breaking": true`).

Writes to a typed scope are checked: the entity id names its type (`deal:42`), the attribute is declared (unless
the schema's `mode` is `open`), and the value parses (`$120,000` is stored as `120000`; a closed enum's `HIGH` as `high`).

## Extraction

A model reads episodes into facts where that is turned on. It is off by default: episodes are kept and searched as
text, and the only facts written are those an episode's type writes with no model (a meeting's attendees, a CRM
record's changed fields, an incident's status). An org or team turns it on with `set_settings {extract: true}`
(`ampup-memory org settings <org> --extract true`); the server's `AMPUP_MEMORY_EXTRACT_GOAL_BLIND=1` turns it on in
every scope, whatever the settings say, and is how a `serve --local` server turns it on. Which episodes, once on:

- **What the schema's `extract` section names** (goal-oriented extraction). Each episode is read with the
  schema's types and its episode type's catalog; each fact cites the unit it comes from.
- **Starter documents** (a repo's `CLAUDE.md` and rules), always.
- **Everything else**, goal-blind. The server's `AMPUP_MEMORY_EXTRACT_GOAL_BLIND=0` turns this part off on every
  scope, whatever the settings say.

No episode is read by both. The goal-blind prompt keeps nine kinds of fact (decision, issue, owner, how_it_works,
how_to_enable, supports, shipped_in, changed_in, requested_by), and a fact is kept only if its quote, at least 12
characters, occurs in the text.

```json
{"name": "deals", "description": "Know where every deal stands",
 "guidance": ["Keep what the buyer says hurts, and who else they look at."],
 "types": {"deal": {"predicates": {"budget_note": {"type": "string", "description": "the budget as stated"}}}},
 "extract": {"sources": {"prefixes": ["gmail:"], "about": ["deal"]}, "facts_per_episode": 40}}
```

- `sources` takes `prefixes`, entity types the episodes are `about`, and `from` / `to` times. `"sources": {}` is
  every episode.
- `facts_per_episode` caps one episode's facts; `facts_per_1000_chars` raises the cap for a longer text, to that many
  for each 1,000 characters the model reads.
- `"outcomes": true` (or a list of source prefixes) also asks for what the text reports happened, dated.
- `"reconcile": true` reconciles what the model reads with what memory holds, as goal-blind reads are: a repeat is
  dropped, and a fact whose value replaces a known one of the same subject and attribute (a routine, a plan, a job
  that changed) ends it. For a memory whose texts restate what changed; off, every fact read
  is kept and nothing is ended.
- `"writer": {"id": "person:me", "names": [...]}` files every fact about the episodes' one writer under that id.
- `"conflicts": true` keeps facts that disagree apart where the team's or org's `conflicts` setting doesn't say:
  for a memory with no directory to hold the setting, such as a personal one a local server keeps.
- `"style": "statements"` writes each fact as one self-contained sentence under one subject, its predicate a kind
  (`decision`, `commitment`, `plan`, `fix`, …). To write only some sources that way, name them:
  `"style": {"statements": ["slack:", "email:"], "internal_meetings": ["gong:"]}`. `internal_meetings` takes a
  meeting only when every participant it lists is a `rep:` and it is about no deal, account, contact or lead; every
  other episode is read with its type's fields. A sentence opens no items: a promise in it is a `commitment` fact, not
  a `commitment:` entity with its own owner and due date, so nothing flags it once its date passes. The built-in
  `sales` schema does this from version 8. An org on version 7 keeps it until an admin sets the newer one
  (`ampup-memory schema set <scope> sales`), and episodes already read are not read again unless you run a backfill.
- Each episode is read once per schema version. `ampup-memory backfill <scope>` reads the history with the schema as it
  stands (`--dry-run` estimates tokens, and dollars with `--price <in>,<out>` per million; `--max-episodes`, `--max-usd`).
- `ampup-memory extract [scope] [--limit N] [--dry-run] [--branch b] [--local DIR]` runs once. `--dry-run` prints what
  it would add and end, one JSON line per episode: audit it before turning extraction on over real data.

New facts are reconciled with what is known before they are committed. The model sees only facts every reader of
the new episode may already read. A repeat is dropped; a fact that supersedes an old one ends it with a closure
citing the new episode. Nothing is deleted.

Every fact has an origin, read from the episodes it cites: `observed` (a record a connector or system delivered, a
document loaded), `stated` (a person's words: a call, an email, a chat message) or `agent` (an agent's
`remember_memory` note, a message a bot or an app posted). A fact only an agent wrote never ends one that was
observed or stated, only another agent's: the model's `supersedes` is kept as `conflicts` where the scope keeps
them, else as new. A note a connected app sent a local server ends only that app's own earlier facts: anything
another source gave is kept in conflict with it, and so is another value of one answer (a job, a city) whatever the
model called it. Recorded in conflict, an agent's newer value doesn't replace the older at read time: the older
stays current, marked with the dispute, until the person settles it (`resolve_conflict`, Studio's Review). Search
ranks an agent's fact a little below what was observed or stated and says so beside it ("an agent concluded,
2026-11-12"; `origin` in JSON).

Saying something again is no news. A new fact that gives the value an open fact gives, in the same words or in
others, is a repeat from any source and however much later: the known fact keeps the time it was first stated, and
only a changed value supersedes. A repeat counts as support only from an independent source: another source than
every one that stated the fact (a note's author counts once, whatever they label their notes), not an agent's text,
and not an echo. An echo is a note whose writer was served the fact by a read (`search_memory`, `get_episode`,
`/search`) on the same server in the hour before writing it: it is dropped and counts
for nothing. Reads give `corroboration`, how many independent sources the reader may read say what a fact says (a
search's text says "3 sources say so" beside a value more than one says), and a value marked `stale` is fresh again
only when an independent source states it again. Nothing ranks by `corroboration`: what is said often never ranks
first for being said often.

An episode the model refuses is tried three times, then given up on. While the API is down or refuses the key,
nothing is given up on and the worker backs off. Refused facts are counted on `/metrics`
(`memstore_extraction_refused_facts_total{reason}`) and in `GET /doctor`.

Entity names are normalised: `BillingExport`, `billing-export` and `the billing export` are all `billing export`.

## Typed queries

Queries are JSON, the same over `POST /query`, MCP `query_memory` and `ampup-memory query <scope> <user> <json>`:

```json
{"type": "deal",
 "where": [{"attr": "stage", "in": ["proposal", "negotiation"]}, {"attr": "amount", "gte": 50000},
           {"rel": "account", "to": {"where": [{"attr": "industry", "eq": "insurance"}]}}],
 "select": ["stage", "amount", "owner.name"], "order": [{"by": "amount", "dir": "desc"}]}
```

- `find`: `entities` (the default), `facts`, `count` (with `group_by` and `metrics` such as `{"sum": "amount"}`),
  `changes` (what started or ended in a window), `passages`, or `schema`.
- `where` clauses all hold: `{"attr", <op>: v}` with `eq ne in gt gte lt lte between exists missing contains
  older_than within`; `{"rel", "to": query}`; `{"rel_from", "from": query}` (two hops at most); `{"any": [...]}`;
  `{"not": clause}`.
- `id`, `match` (`{"name": "acme"}` resolves names and aliases), `text`, `select` (`owner.name` follows a
  reference), `order`, `include: ["evidence"]`, `limit` (at most 500) and `cursor`.
- `{"metric": name}` runs one of the schema's named metrics.
- `time`: `now` (the default), `all`, `{"as_of": T}` or `{"between": [T1, T2]}`.
- A cursor reads the memory its first page read (branch heads, time, index versions), so pages never repeat or
  skip a row when writes land between them.
- A mistake comes back as a reason: `type deal has no attribute "colour" (attributes: …)`.

### Passages

```json
{"find": "passages", "text": "security review",
 "about": {"type": "deal", "where": [{"rel": "account", "to": {"where": [{"attr": "industry", "eq": "insurance"}]}}]},
 "evidence": {"source": ["email", "call"], "occurred": {"gte": "2026-09-01"}}, "limit": 10}
```

- Each episode is one passage: its whole text is scored by keyword once and embedded as one vector. With
  `AMPUP_MEMORY_CHUNKING=on` (deprecated) bodies are cut into chunks of about 1,500 bytes,
  150 of them shared with the next, at paragraph or sentence boundaries, and each episode
  ranks by its best chunk, so one long transcript can't fill the page. A page spreads over kinds of
  source (`"diverse": false` turns that off). Newer sources win near-ties (`"recency": false` turns that off).
- `{"find": "passages", "id": [...]}` reads up to ten passages or episodes by id.
- `group_by` a type rolls hits up to the entities they are about.
- `ranking` says where words alone ranked the answer or some of it
  ([http-api.md](http-api.md#one-search-for-everything)).

## How fact search ranks

`POST /search` and `search_memory` don't run this search on its own: their facts are the graph walk's
([http-api.md](http-api.md#one-search-for-everything)), ranked against the query this way.

- **Keyword:** BM25F over the fact's value (weight 1), subject (0.6), quote (0.5), predicate and date (0.2).
- **Meaning:** cosine similarity of embeddings.
- With the graph ranking off (below), the two are min-max normalised and combined 0.6 keyword / 0.4 meaning
  (reciprocal-rank fusion when a list has fewer than 3 hits). Age doesn't scale scores.
- **Time:** a query that names a time (`Q3 2026`, `last year`, `2026-03-02`) also takes facts stated in that
  window as candidates and ranks them first.
- A search takes the best 300 rows of each list, so its first hits are the same at every `k`.
- **Graph** (on by default; `graph_ranking: false`, a team or org setting, turns it off), as Graphiti
  ranks: keyword and meaning are fused by reciprocal rank with k = 1, and merged the same way with a third list, the
  facts one link from where a walk starts. It starts at the entity a search names by link or id (a pull request's
  or an issue's URL, `owner/repo#N`), else at the entities behind the 5 best hits, and lists what their facts link
  to and what links to them, never through a fact the reader can't read. When a search names an entity, its facts
  come first, then those one link from it, then the rest; each hit says which (`graph.distance` 0 or 1).

## Supersession, closures and stale values

- Under `now` and `as_of T`, a one-valued attribute's current version is the newest one the reader can see. This is
  decided per reader: a newer version from an episode they can't see doesn't hide the older one.
- A closure ends a value with no successor; it applies only to readers who can see its evidence.
- A schema can say where a current value may no longer be true:

  ```json
  "stage":      {"type": "enum", "freshness_days": 45},
  "close_date": {"type": "date", "plan": true},
  "status":     {"type": "enum", "values": ["open", "won", "lost"], "pending": ["open"]}
  ```

  With `freshness: true` on an org or team (or `AMPUP_MEMORY_FRESHNESS=1`), reads mark a value a newer fact restates
  (`later on <date>: "…"`) and a plan whose date passed while still pending. `AMPUP_MEMORY_FRESHNESS_MARKS` (`later`,
  `overdue`, `stale`) picks the kinds. Marks are derived at read time; nothing is written. Off by default.

  Claims of absence ("no new tickets since nine") are marked in the same place whatever the setting:
  `contradicted` when the store received episodes of what they name since, `absence` when it didn't, `stale` once
  one nothing can check is older than 24 hours ([concepts.md](concepts.md#search)).

## Items, freshness and plans

`extract.aggregates` says which of the schema's types are items, and which facts go stale or are plans:

```json
"aggregates": {
  "subject": "deal",
  "items": {"commitment": ["open", "done", "dropped"]},
  "freshness_days": {"status": 30},
  "plans": ["next_meeting", "due"]
}
```

- `items`: dreaming never takes two items for one, however alike they read.
- `freshness_days`, `plans`: what [freshness marks](#supersession-closures-and-stale-values) read for every
  type that has the predicate.
- `elements`, `scale`, `rules`, `every` and `max_wait_minutes` are accepted and have no effect.

## Dreaming (opt-in)

A dream pass catches what write-time reconcile misses: an older value backfilled after a newer one, the same
attribute under two predicate names, two facts saying the same thing, one thing under several names, one thing
filed under two ids.

- It writes only new rows: closures, links between duplicate facts, `_alias` facts. Nothing is deleted.
- Two ids of one type whose keys differ only in spelling (case, `_`, `-`, `/`, `#`: `pr:acme_webapp_412` from a
  chat thread and `pr:acme/webapp#412` from a connector) are merged, without asking a model: the facts about one,
  and references to it, are copied onto the other and ended where they were, so links, search and the thing's page
  read one thing. The id kept is the one in the form the type's description states (`Ids are
  pr:<owner>/<repo>#<number>.`); where exactly one id takes that form the merge applies at once, otherwise it waits
  for review, and two ids that name the thing differently (`_name`, `name`, `title`) are left apart. Ids whose keys
  differ (`#412`, `#413`) are never merged on spelling alone, however alike their names.
- Two ids whose keys differ but whose names the model calls one thing (`person:dana`, named "dana", and
  `person:dana_reyes`, named "Dana Reyes") get an `_alias` as above, and a merge of the same kind proposed for
  review: it never applies before a person approves it (or the review wait passes). A short name that is part of two
  or more longer names beside it (`Dana` beside `Dana Reyes` and `Dana Ortiz`) is merged into none of them.
- It runs per audience: everyone (`*`) first, then each group and role, then each person's own memory (`user:`),
  so the model never sees another audience's facts. A narrower audience weighs only the parts that hold a fact of
  its own: what everyone may read is weighed once, in everyone's pass, and its decisions hold for everyone.
- Code checks every decision: a list-valued or role predicate is never ended, a record of an event is never ended.
- It runs only on scopes `AMPUP_MEMORY_DREAM_ON` names (an org's scope, `org:acme`, covers its teams; `-team:acme/eng`
  or `-team:acme/*` leaves teams out), once a day, over every audience
  with at least `AMPUP_MEMORY_DREAM_FACTS` (20) new facts of its own, each within 100
  model calls a pass. A pass that was cut off or left work is gone on with later that day, hourly, until nothing is
  left or the scope's passes made `AMPUP_MEMORY_DREAM_CALLS_PER_DAY` (2000) calls that day.
- Where the scope's `extract` is off (the default), it leaves facts as they are: no new decisions, none that waited
  applies, and Review lists none waiting. What it applied before stands and can be undone. Turned on, it goes on.
- `ampup-memory dream [scope] [--dry-run] [--calls N] [--local DIR]` runs a pass now.
- Undo: `ampup-memory retract-facts <scope> --extractor dream:<model>@s2` takes back everything a dreamer wrote.

## Indexes

Each scope has a derived index at `AMPUP_MEMORY_INDEX_URI` (a path, `gs://…` or `s3://…`; default
`~/.cache/memstore/index`, or `<dir>/index` under `serve --local`). It holds the open facts, the closed (superseded)
facts and the passages, as Lance datasets. Rows are trusted only for data files still in the table's current
snapshot, so a deleted row is never served.

```bash
ampup-memory index org:acme                          # bring the indexes up to date
ampup-memory index status org:acme                   # covered heads, the unindexed tail, the configuration
ampup-memory index org:acme --wait --timeout 600     # wait for a server's background update
ampup-memory index rebuild org:acme --to /tmp/rebuilt
ampup-memory index verify org:acme                   # incremental index against a rebuild
ampup-memory index list org:acme
ampup-memory index drop org:acme <dir>               # an index of another configuration
```

A change of embedding model or chunking builds a new index beside the old one; switching back finds the old one.

## Embeddings

| `AMPUP_MEMORY_EMBED` | Backend | Default model |
|---|---|---|
| `local` | fastembed in-process; files fetched once into `AMPUP_MEMORY_MODEL_DIR` (`~/.cache/memstore/models`) | `bge-small-en-v1.5`, 384 dims |
| `openai` | OpenAI's embeddings API or any server with the same `/embeddings` shape (`AMPUP_MEMORY_EMBED_URL`) | `text-embedding-3-small`, 1,536 dims |
| `openrouter` | OpenRouter's embeddings API with `OPENROUTER_API_KEY` | `qwen/qwen3-embedding-8b`, 4,096 dims |
| `off` | none: searches rank by keyword alone; nothing fetched or called, whatever keys are set | none |

Unset: `openai` with `AMPUP_MEMORY_EMBED_KEY`/`_KEY_FILE`, else `openrouter` with `OPENROUTER_API_KEY`, else `openai`
with `OPENAI_API_KEY`, else `local`. `cargo run` and `cargo test` pin `local` (`.cargo/config.toml`).
`AMPUP_MEMORY_EMBED_MODEL` and `AMPUP_MEMORY_EMBED_DIMS` override the model. `ampup-memory embed <text>` prints which backend
is active.

`AMPUP_MEMORY_EMBED_CACHE` (a directory, `gs://`, `s3://`, `file://` or `off`) keeps every vector by the SHA-256 of
its text, so the same text is embedded once wherever it is indexed. `serve --local` keeps it in
`<dir>/embeddings`; other processes keep none unless it is set.

Vectors of text the index doesn't hold yet are also shared by a deployment's processes for about 20 minutes, by the SHA-256 of
the text, in each namespace's own index directory (`<index>/<namespace>/hot-*`), so new text is embedded once, not by
every server that searches it and again by the index update. They are deleted with the namespace's index. Embeddings
count toward no org's model tokens; `memstore_model_spend_usd_total` has their cost where the API reports one.

## Loading a corpus

`ampup-memory load <dir>` loads `episodes*.jsonl`, `facts*.jsonl` and `closures*.jsonl` (facts stand in for
extraction). It is idempotent: an episode or fact already committed is skipped. `--workspace`, `--branch`, `--fresh`
and `--local` apply. `ampup-memory gen <seed> <episodes> <dir>` writes a synthetic corpus with gold questions, and
`ampup-memory eval <dir>` answers them.
