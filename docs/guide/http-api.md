# HTTP API

`ampup-memory serve` listens on port 8080 by default (`ampup-memory serve [scope] [port]`). Bodies are JSON. On a server
with sign-in, send `Authorization: Bearer <token or msk_ key>` and select memory with `x-memstore-org` and
`x-memstore-team` headers (or `?org=&team=`). A client that isn't an MCP client can use a member's personal key
(`ampup-memory apikey create --personal`), which acts as them on the memory routes below
([security-model.md](security-model.md#personal-keys)). `serve --local` takes no credentials.

Examples below run against `ampup-memory serve --local` on `localhost:8080`.

## The learning loop

| Route | Body | Answer |
|---|---|---|
| `POST /remember` | `{source, body, for?, acl?, mine?, document?}` | `{episode_id, scope, readers, source, source_sent, redacted}` |
| `POST /sessions` | `{context?, harness?, max_chars?}` | `{session_id, situation, advice, evidence, skills}` |
| `POST /advice` | `{question, session_id?, moment?, conversation_so_far?, format?, max_chars?, procedures?, notes?}` | `{situation, advice, skills}`; 503 with no model set up, its `error` saying how to set one |
| `POST /sessions/end` | `{session_id, transcript?, outcome?, reward?, reason?}` | `{ended, served, session_id}` |
| `POST /runs` | `{task, trace, used?, outcome?, advice?}` or `{runs: [...]}`; an org admin's `{import: <label>, runs: [...], acl?}` | `{run_id}` or `{run_ids}` (an import: `{run_ids, recorded, already, import}`) |
| `POST /runs/reward` | `{run_id, reward, reason?}` or `{rewards: [...]}` | `{run_id}` or `{run_ids}` |
| `POST /sessions/prs` | `{repo, number, branch?, event, at?, by?}` | how many sessions it reached |
| `POST /usage/local` | `{machine, days: [{day, use, work, skills}], plans?}` or `{check: true}` | `{local_usage, days}`: what the caller's own machine worked out their agents used, by day, each day in place of what that machine sent for it before. A row of `use` may say its `repo`; `{check: true}` also answers `repos`, those the caller's own sessions named, and any other is kept as none. A row of `work` or `skills` may say its `agent`, where `{check: true}` answers `by_agent: true`. Where it answers `failures: true`, a machine that couldn't work its totals out may send `{failed, client, os}` instead: the step that failed (`memory`, `node_download`), the client's version and the system's name, logged and counted in `memstore_usage_local_failures_total`. Where it answers `whose: true`, a machine may ask whose the sessions in its logs are: `{machine, whose: {<day>: [<session>]}}`, a session being the first 32 hex digits of the sha256 of its id, answers `mine` and `theirs` in the same shape (`theirs` recorded as another member's, who isn't named), `counted`, the days another member's totals from that machine already hold what was recorded as nobody's, and `sent`, the tokens that machine last sent of each day as the caller's. Such a day is sent with `shared: true` and only what is in `mine`. Taken only while the org's `local_usage` setting is on (`{"local_usage": false}` while it is off), from a member as themselves; any other field is refused. Read back by `team_usage` below |
| `POST /advice/seed` | any | `{advises: false, why}`: removed; kept so older clients stop sending a repository's material |

```bash
curl -s localhost:8080/remember -d '{"source": "note:deploy", "body": "Deploy billing with ./deploy.sh billing. Never from a laptop on Fridays."}'
# {"episode_id":"9b26…","readers":"only this server's one caller (the person who runs it on this machine) and the keys made on it, which read as them","redacted":0,"scope":"org","source":"mcp:remember_memory:service caller:note:deploy","source_sent":"note:deploy"}

curl -s localhost:8080/sessions -d '{"context": "deploy the billing service", "harness": "curl"}'
# {"advice":null,"session_id":"6512edd0-…","situation":null}
# with no model set up, "advice_off" says so and what command turns advice on; the session is recorded all the same

curl -s localhost:8080/sessions/end -d '{"session_id": "6512edd0-…", "transcript": "Deployed billing with ./deploy.sh.", "outcome": "deployed", "reward": 1}'
# {"ended":true,"served":[],"session_id":"6512edd0-…"}
```

- `/remember`: `for` is `"me"` (the caller's alone, as `"mine": true`) or `"team"` (everyone who reads the scope), or
  `"team_rule"` (a rule for everyone, handed to each person's sessions it bears on: an org admin's alone to set, at
  most 600 characters, refused with an `acl`); a caller no `user:` entry names (a service key) is refused `"me"` with a 400 rather than written for everyone. `acl`
  entries must be ones the caller holds. With neither, the note is readable by everyone who reads the scope. On
  `serve --local`, which has one caller, every note is that caller's (and its keys', which read as it), and `readers`
  says so. The episode's source records its author: `source` is what was stored
  (`mcp:remember_memory:<caller>:<source>`), `source_sent` what was sent, and `redacted` how many credentials or
  personal identifiers were masked in the body before it was stored. `document` (a key under `starter/`) writes a new
  version of that document.
- `/sessions/end` and `/advice` in a session: only the person who started the session may use it; anyone else
  gets 404.
- Once any of a session's conversation is forgotten, the memory keeps no whole text of that session again: a
  `conversation_so_far` sent whole, or the `transcript` of its end, is left out, and the end's record is written from
  the parts that are left. The answer says so: `{"forgotten": true, "why"}`, in `text` for a stop event. Forgetting
  some of a session that has ended takes its record too: the session stays listed without its name, outcome and
  verdicts, and without its opening ask where that was forgotten.
- `/browse {"op": "open_traces", "mine"?, "limit"?, "offset"?}` lists every member's session transcripts, newest first,
  to each member of an org whose `open_traces` setting is on (403 otherwise, to every key, and in a team's memory):
  `{traces: [{id, title, harness, repo, parts, first_at, last_at, mine}], total, next_offset}`. `{"op": "open_trace",
  "id", "from"?}` reads one's `text`, a page at a time (`next_from`). Neither says whose a trace is, and email
  addresses and home directories' names are masked; what the text itself says may still tell. `/me`'s
  `capabilities.open_traces` says whether the caller reads them.
  Claude Code sessions a member's own trace key sent over OpenTelemetry while the setting is on are among them, with no
  `repo`; one the plugin's hooks kept too is listed once, as the hooks' transcript.
  Messages appended with `POST /turns` are not listed or read here, nor taken by `/forget {trace}`.
- `/sessions/prs` reports what became of a pull request a session opened or pushed to (`merged`, `closed`,
  `reverted`, `regression`). A revert or a regression marks its sessions failed; a merge marks them succeeded
  (0.5, then 1 once it has stood 14 days).

Details of advice, runs and sessions: [advice.md](advice.md).

## Reading

| Route | Body | What it reads |
|---|---|---|
| `POST /search` | `{"data": [[row, query, k?, valid_at_µs?, snippet_chars?, page?, options?]]}` | Every kind of thing at once ([below](#one-search-for-everything)): what the query names, the episodes whose text matches, and the facts one link from them (`k` default 10; a negative `valid_at` searches all history). `options` (`true`, or an object of `start_date`, `end_date`, `episode_type`, `kinds`, as `search_memory` names them) narrows it; without them the answer is the same object. When the source text can't be searched in time, the facts still answer and `partial` names what was left out |
| `POST /query` | `{"data": [[row, <query JSON>]]}` | Typed queries, passages, metrics ([schemas-and-queries.md](schemas-and-queries.md)) |
| `POST /episode` | `{"data": [[row, episode_id, near_text?, max_chars?]]}` | An episode's text; `episode_id` may be a passage id a search showed (`9b26c2aadfb65ce3#0`) |
| `POST /document` | `{"data": [[row, key, at_µs?, max?]]}` | A document's version at a time; a key ending in `/` lists |
| `POST /turns` | `{app, session_id, messages: [{id, role, content, at?, tool?}], repo?}` | Keeps messages at the end of one of the caller's own sessions ([below](#your-own-sessions)) |
| `POST /turns/sessions` | `{app?, since?, limit?, offset?}` | The caller's own sessions, newest first |
| `POST /turns/forget` | `{app, session_id, seq?}` | Forgets one message appended to a session of the caller's, or everything kept of the conversation |
| `POST /turns/search` | `{query?, session_id?, app?, role?, since?, until?, limit?}` | The caller's own past sessions, by keyword ([below](#your-own-sessions)) |
| `POST /turns/read` | `{session_id, app?, from_seq?, kind?, limit?}` | One of the caller's own sessions, its turns in order |
| `POST /turns/resume` | `{repo?, not_app?, app?, session_id?, exact?, status?, not_session_id?, max_bytes?}` | Where one of the caller's own sessions stopped, to carry on in another agent ([below](#your-own-sessions)) |
| `POST /browse` | `{op, path?, …}` | Memory as file trees: `sources/`, `entities/`, `skills/` |
| `POST /facts/list` | `{entity?, entity_type?, predicate?, source?, tags?, status?, text?, limit?, cursor?}` | Facts the caller may read, newest first |
| `POST /advice/list` | `{space?, category?, situation?, text?, …}` | Situations whose advice the caller may read, with evidence tallies |
| `POST /lessons` | `{space?, person?, key?, since?, limit?, days?, as_usage?}` | What it learned: each lesson with the runs it came from and the sessions it was served in, and how each went |
| `POST /pin` | `{ttl_secs?}`, `{renew}`, `{release}` | A leased pin; read through it with `x-memstore-at: pin_…` or `?at=` |
| `GET /me` | | The caller, their groups, selected scope and its `org`, memberships, the org's memory profile, and `capabilities`: for each org they belong to, `{admin, activity, review, lessons, advice_everyone, about, context, open_traces}`, what the `/admin` reads of its admins, owner review, `/lessons`, `advice_usage` with `"person": "*"`, `/about`, the context and every member's traces (`/browse {"op": "open_traces"}`) would answer them (from the directory, so an org whose cell is down still says) |
| `GET /doctor` | | What the memory runs for this caller: extraction, compiling, advice and its evidence bar |
| `GET /ready` | | 503 during startup, shutdown, or blocked directory or writer state. 200 when ready to receive traffic |

The read routes use a row protocol so the same endpoints serve as Snowflake service functions
(`{"data": [[row, args…]]}`, answered as `{"data": [[row, result]]}`) and BigQuery remote functions
(`{"calls": [[args…]]}`, answered as `{"replies": [...]}`).

```bash
curl -s localhost:8080/query -d '{"data": [[0, {"find": "passages", "text": "deploy billing", "limit": 3}]]}'
# {"data":[[0,{"find":"passages","results":[{"id":"9b26c2aadfb65ce3#0","snippet":"Deploy billing with …", …}], …}]]}

curl -s localhost:8080/search -d '{"data": [[0, "how do we deploy billing", 5]]}'
# {"data":[[0,[]]]}   facts only: empty until a model has extracted some
```

### One search for everything

Every search (`/search` with `options`, `search_memory`, its text answer, the prompt hook's recall, `ask_memory`)
answers with three lists, in this order:

- **By name** (`named`). What the query names exactly: a pull request or ticket by its number (`#413`,
  `ampup-memory#413`, `PR 413`, `PDE-6288`) or URL, an episode or session by its id, a skill or advice note by its
  name. Each is its own row, first.
- **The hybrid list** (`passages`). One search of the episodes' text, by keyword and by meaning together: the 50
  best episodes, each one row of its kind (`pr`, `ticket`, `thread`, `session`, `advice`, `skill`, or its source's
  kind, `email`, …), shown by the part of it that holds the most
  of the query's words, each counted once. Up to 5 advice notes and skills are searched for apart and added to
  the 50. An episode that matches only in meaning is a row like any other. Working files (an index, a skill's
  graph, a connector's state) are never rows.
- **The graph list** (`hits`). Facts about, and one link from, the entities the query names, or, when it names none, the
  entities the hybrid list's first 5 rows are about: at most 20, less every fact that cites an episode the hybrid
  list already holds. Facts that only match the query's words or meaning are not part of this answer.

No model rates the rows. The hybrid rows come in the hybrid search's order and are cut at the one steep drop in
their scores, if there is one. A row's score is the hybrid search's own: the reciprocal-rank fusion of its keyword
and meaning rankings, scaled so that a row first in both scores 1, a row first in one alone 1/2, and a row 50th in
one alone about 0.27. The rows that score at least the lowest one above the drop are kept and the rest dropped. A
drop is steep when the scores above and below it differ by 0.3 on average and fall
by half of that within three rows. With no steep drop, every hybrid row is kept. The
graph rows follow in the walk's order, never cut. A fact is left out for any episode the hybrid list found, also one
the cut then drops, so an answer can hold neither the fact nor its episode, mostly in a memory of a few hundred episodes
or fewer. `/query` with `{"find": "facts"}` reads the selected memory's facts without that step.

A search made while new texts are still being indexed ranks those by meaning too where it can embed them in about 2
seconds and they are 500 or fewer. Where it can't, they are ranked by their words alone, no hybrid row is cut, and the
answer says `"ranking": "partly_keyword"`: after a large import, older texts ranked both ways can still crowd new ones
out of the 50 rows until they are indexed. `"ranking": "keyword"` says the query itself had no embedding.

A search that left something out says so in `partial`, a list of `{part, reason}`: `passages` where the source text
failed or timed out, `another_scope` where a search of another scope you read failed, and `new_passages` where more new
texts were waiting to be indexed than a search may read. It names no scope and no error; the server's log has both.
`/query` carries `partial` too, and `search_memory` and `ask_memory` say it in words.

With `options` or without, `/search` answers:

```json
{"named": [{"kind": "pr", "title": "…", "episode_id": "…", "source": "github:acme/app#413", "named": true, …}],
 "hits": [{"kind": "fact", "source_kind": "github", …}],
 "passages": [{"kind": "advice", "title": "…", "text": "…", "score": 0.0328, …},
              {"kind": "note", "source": "mcp:remember_memory:service caller:policy:refunds", "source_sent": "policy:refunds", …}],
 "groups": ["advice", "pr", "fact"], "counts": {"fact": 12, "advice": 1, "pr": 2},
 "cursor": "…"}
```

A note's `source` is the stored one, which records its author
(`mcp:remember_memory:service caller:policy:refunds`). `source_sent`, beside it, is the source its caller gave
`/remember` (`policy:refunds`): read that instead of cutting the prefix off. It comes on the `named` and `passages` rows,
in a fact row's `source` object, and on `/query`'s passages. It is absent on what no caller named: a connector's or an
ingested record, and what the memory files under someone's name itself (anything under `memstore:`, and sources that
start `keep`, `run:`, `advice-trace:` or `close:`). It is cut from `source` at the first `:` after the author, so where a
keys file or a JWT names a caller by an id with a `:` in it, `source_sent` starts with the rest of that id. Emails and
service keys' names have none.

`groups` names the kinds, those named first, then the hybrid list's in order of their first row, then `fact`, for a
page to show a group per kind; `counts` how many rows of each this page answers with. `named`, `passages`, `groups`
and `counts` come on the first page only. `"kinds": ["pr", "ticket"]` narrows the rows to those kinds and leaves the
graph list out. `fact` is not a kind to ask for: facts are no longer searched by themselves, only reached by the
graph walk. Before this, a caller that passed no options got a bare list of facts; it now gets this object.

`/browse` operations: `ls` (a folder's children, paged with `limit` and `after`), `episode` (text and the facts
citing it, with when it reached memory, `recorded_at`, and who may read it, `readers`), `episodes` (the source
records the caller may read, newest first: what a connector, a program or a person added, never an agent's sessions,
a person's own notes or the memory's own documents; narrowed by `kind` (what a source starts with: `slack`,
`github`), `source` (prefixes), `about` (entity ids, or a name as a pull request, ticket or Slack
thread gives it), `ids` (these records alone), `occurred` (`{"gte", "gt", "lte", "lt"}` in microseconds) and
`ticket` (`{"state", "priority"}`, the tickets whose text says so);
`"order": "oldest"` reverses it and `"by": "recorded"` orders by when each reached memory; a page of `limit` (50, at
most 200) rows from `cursor`, each with its `title`, first `line`, `about`, how many `facts` cite it and what its text
`says` of it (`title`, `customer`, `people`, `state`, `priority`, `minutes`, `amount`, each where it does; with `"grouped":
true`, a pull request once, its reviews and review threads as its `parts`: their ids, and `about` whom they name), beside the
`count` matched, the `week`'s, the `latest`, the week's `busiest` accounts, and how many there are of each of the `kinds`
and in the `groups` of sources holding the most; with `"people": true`, also `people`: each person, contact, account and
deal those records are about, as `{id, name, count, latest}`, most records first and 5,000 at most, and whom the newest
200 pull requests, tickets and Slack threads name in their text alone, by that name), `branches`, `schema`, `facts`, `advice`, `scopes`,
`sessions_had` (which of `ids`, at most 1000 of the caller's own session ids or their agent's ids for them, this memory
had already: `kept`, and `not_kept` for one forgotten, discarded or run with saving off),
and `home` (what Studio's Home shows, in one request:
the root's counts, the week's facts, lessons and advice served, the reviews waiting and the dream's last pass, as
counts and short lists, each part null where the caller may not read it; parts not worked out within a second are
named in `pending`, to ask for again with `"parts": [...]`). The root's folders carry a `count` once the
caller's counts are worked out, in the background: a first listing may show every folder without one, and after the
memory moves on a listing answers the last counts while newer ones are counted. `advice_usage` (the Advice page)
lists each advice note the caller may read (without its `text` and `when` for `"light": true`) with how often it was used and how those sessions went, over the last
`days` (all when absent) and with `person`'s own notes in place of the caller's (as `/lessons` below); the list
carries each note's counts and `sessions_count`, not its sessions. `"person": "*"` lists every person's own notes
beside the team's, each with its `owner`, and answers `"everyone": true`: only for a caller who reads all of the org's
memory (the platform's operator, or a super admin, signed in as themselves), refused with a 400 to anyone else. `"note":
"<key>"` reads that one note with its `sessions` (the caller's own, or everyone's for those who read everyone's), and
lists nothing for a note the caller may not read; with `"person": "*"`, each person's own note by that key.
`team_usage` (Studio's Usage pages) answers what each person's agent sessions of the last `days` (30, at most 365) used and how
they went: tokens and list-price cost by day, model, repository and agent (`use`), sessions, outcomes, corrections and
tool calls by day, repository and agent (`runs`), pull requests, most-called tools and kinds of task, never a prompt or
code. It is everyone's (`"of": "everyone"`) for the org's admins while the org shows its people's activity, and the
caller's own alone (`"of": "you"`) for anyone else. `"members_of": "<team>"` asks for one team's people's (`"of": "team"`):
their use wherever they worked in the org's memory, for that team's admins (`team admin`) and the org's, while the org
shows its people's activity, refused with a 400 to anyone else. The team's people are those added to it by name, not
those only an email domain or a provider's group admits. `may` (`{"everyone", "teams"}`) says which the caller may ask for, and everyone's also has `teams`, the ids of those of them on each team. Where the org takes `POST /usage/local`,
a person also has `work`, `skills` and `plans`, and their machine's count of what their agents used stands in place of their
sessions' over the days it covers, unless the sessions counted more. A person's sessions alone, unless
`"automated": true` asks for a program's.
`taught` (a person's Usage page) answers what the caller's own sessions of all time taught the team's advice (`taught`, how
many notes) and what came of it over the last `days` (30, at most 365): how many of other people's sessions those notes
helped (`helped`) and the caller's own sessions they came from
(`sessions`, at most 5). It names no one else and none of their sessions, and doesn't say how others' sessions went.
`"user": "<id>"` asks for one person's, with that (`good`, `bad`), for the org's admins alone, refused with a 400 to anyone else.
Refused to everyone while the org's activity setting is off. With `"wait": false` it may answer `{"working": true}` while
it is worked out: ask again in a few seconds. A path is a JSON array of segments:

```bash
curl -s localhost:8080/browse -d '{"op": "ls", "path": ["sources"]}'
curl -s localhost:8080/browse -d '{"op": "ls", "path": ["entities", "deal", "42"]}'
```

### Your own sessions

`/turns/search`, `/turns/sessions`, `/turns/read` and `/turns/resume` answer from the transcripts the coding-agent hooks keep
([coding-agents.md](coding-agents.md)) and the messages any app appends with `POST /turns`, to the person whose sessions they are and to nobody else. Another member, an
admin, the operator and every service key get the answer an unknown session gets. `/search` and `/advice` never return a
turn.

- `/turns/search` with a `query` answers `{turns: [{id, kind, session_id, app, repo, seq, role, at, episode_id, unit, snippet}],
  partial}`, best match first. `role` is `user`, `assistant` or `tool` (a tool's call or its result). `since` and `until`
  are dates or RFC 3339 times. `limit` is 10 by default, 50 at most. `partial: true` says that so much was sent lately
  that some of it wasn't searched yet. The first 8 KB of a turn are searched.
- With no `query`, as `/turns/sessions` does, it answers `{sessions: [{session_id, app, repo, title, first_at, last_at}], more}`, newest first.
  `first_at` is when the session began, and null while more than the server reads at once isn't indexed yet.
- `/turns/read` answers `{session_id, turns: [{…, text}], next_seq, next_kind}`, from turn `from_seq` on, 20 turns by default, 200 or
  about 1 MB at most. `next_seq` is where the next page starts, or null, and `next_kind` the `kind` to send with it.

- `/turns/resume` answers `{session_id, app, repo, title, last_at, turns, from_seq, whole, document, episodes, text}`
  for the session named, else the caller's newest in `repo` that `not_app` didn't run (or that `app` ran). `text` is a
  handoff for another agent to carry on from: what the session first asked, then its last turns, as many as fit
  `max_bytes` (24,000 by default, 96,000 at most), each cut short (4,000 characters of a prompt or an answer, 600 of a
  tool's call or result), and always the last thing the person said. It is as current as the hooks' last send, which
  follows each turn. `session_id` is null where there is none to resume.

  Work carried from agent to agent is one chain: a session that took another up says so in its checkpoints
  (`/transcripts`' `resumes`), and the chain is named by the id of the session it began with (`chain`), in every
  agent. Whichever of its sessions `session_id` names, the one read is the chain's holder, the session that took it
  up last (`members` lists them in order), so a third agent carries on from the second; `exact: true` reads the
  session named itself. A session that went on after another took its work up is a branch: the handoff says it is
  there, and it is read by its own id with `exact`. The session asking (`not_session_id`), where it holds the chain
  already, is handed nothing. `status: true` answers only `{chain, members, holder, holds}`, none of its turns.
  The handoff also says where the session's checkout stood (`checkout`: the origin without what signs in to it, the
  branch, the commit, and whether files were uncommitted or commits unpushed, which another machine doesn't have) and
  whether its agent stopped it at a usage limit (`stopped: "usage_limit"`). Only the caller's own sessions are ever
  looked at: an id of someone else's session, or of a chain of theirs, names nothing.

A turn's `kind` is `transcript` (sent by a hook to `/transcripts`) or `turns` (appended), each with numbers of its own;
one session may hold both, the transcript's first. `id` names a turn whole.

Of a transcript, `seq` orders the turns and stays the same when a part of the transcript is sent again. It has gaps: it is the
transcript entry the turn's part starts at times 1,000,000, plus the turn's paragraph in that part (`unit`, which
`get_episode` takes as `around: "p<unit>"` with the `episode_id`). `at` is when the part was sent.

**Appending** is for trying out, and off unless the server sets `AMPUP_MEMORY_APPEND_TURNS=1`: until then `POST /turns`
is refused (403), and everything else here goes on answering, forgetting included. Each call is a commit of its own to
tables every other write shares, and a hosted catalog limits those: BigLake takes 5 updates of a table every 10 seconds.
There (`AMPUP_MEMORY_PLATFORM=gcp`) a server sends 4 and lets appends use a quarter of them, so that they can't keep
other writes from landing: one append every 10 seconds, for everyone on that server.
More than that waits up to 20 seconds for its turn, then gets the `503` below. One that others keep landing before gives up
after about 30: while other writes take the whole rate, no append lands. **Don't turn it on against a hosted catalog** until
appends no longer commit one by one. Elsewhere, as on a local store, appends aren't held.

`POST /turns` keeps up to 200 messages (2 MB, 256 KB each; 32 MB a session) at the end of the session
`session_id` of `app`, which starts with its first. The server numbers them 1, 2, 3 with no gap, whichever server takes
them, and answers `{first_seq, last_seq, stored, duplicates, messages: [{id, seq}]}` once they are committed.

```bash
curl -s localhost:8080/turns -d '{"app": "helpdesk", "session_id": "chat-42", "messages": [
  {"id": "m1", "role": "user", "content": "Where is my order?"}]}'
```

- `id` is the client's own for the message. After a timeout, send the same request again: a message among the session's
  last 200 keeps the number it got and is not stored twice. One older than that is stored again.
- `role` is `user`, `assistant` or `tool`; `tool` names the tool called or answering. `at` is a time, never later than
  the server's now.
- Whose session it is comes from the sign-in, and only a person's is taken: every service key, a personal one too, is
  refused (403). Two people's sessions of one app and id are two sessions.
- Each call is a commit of its own, and stores the session's current block of up to 200 messages again with the new ones
  in it. Send what belongs together (a question, the tools' results and the answer) in one call.
- What looks like a secret is taken out, and personal identifiers where the org's `pii` setting is on. Where the memory
  keeps no transcripts the answer is `{stored: 0, off: true}`.
- `503` with `Retry-After` says that others kept writing to the same memory, or that no turn came up under the limit
  above, and nothing was kept: send it again.
- A server from before this route answers `{"ok": true}` to it and keeps nothing: an answer without `stored` is one.

**Forgetting.** `POST /turns/forget` with `seq` forgets that message; without it, everything kept of the conversation:
every message appended to the session, every part of its transcript sent to `/transcripts`, what a coding agent's hooks
keep of it (each session the memory opened in it, with its conversation, the record written at its end, the hook's note
and its row in the log of sessions) and, of a Claude Code session, the OpenTelemetry records whose every span names the
caller. When it answers, no version of the message is read, nor a fact that cites it. Sent again, the message is not
kept (`forgotten: true` beside its `id`), and a forgotten session takes nothing more through `/turns` or `/transcripts`
(`{stored: 0, forgotten: true}`). A message or part on its way when the session was forgotten is hidden as it lands.

A delete by the session's source (`/retract`) takes the messages that had arrived by then, one still waiting to be kept
too: that one is answered `forgotten: true` with no `seq`. What is sent after the delete is kept.

Once a conversation is forgotten whole, nothing more of it is kept: its next messages, stops, note and end are answered
with success and `forgotten: true`. A new session opened in it (`/resume`) is no new conversation, and nothing of it is
kept either. Advice still works there. A new conversation is kept as usual. The answer says so too (`why`). The sessions
leave every listing and what is counted from them (the Usage page); what model calls used stays counted. Advice's daily
limit counts the sessions started in the last 24 hours, and stops counting one once a purge has deleted it. A forget is
kept once it is answered: one that got no answer may not be, so send it again.

A session goes by its `session_id`. Where a server opens one it doesn't know (`/sessions/end`, or a hook's `get_advice`),
as after the server that held it stopped, `harness` and `thread`, as given to `/sessions`, say which of the caller's
conversations it is of, so that what comes late of a forgotten one isn't kept. They are the caller's own: naming somebody
else's conversation neither reads it nor adds to it.

`found` says whether anything of the conversation was found. `{forgotten: true, found: false}` is final too: the
conversation is forgotten from then on, so what another server still held of it is hidden as it is stored, and there is
nothing to send again. The answer is the same for an id nobody has and for a conversation of somebody else's, which is
left as it is. Only the id's form is checked (400). A person may forget as many conversations nothing is found of in 24
hours as they may start sessions (`AMPUP_MEMORY_SESSIONS_PER_DAY`), then gets 403; one of which something is found is
always forgotten. With `seq`, `forgotten: false` says that no such message
of the caller's is stored.

What was learned from the conversation stays: advice, and the notes its author asked to be remembered or the memory took
from their messages. A fact that cites only its records goes with them, and so does one that cites anything else too, since
a fact is read only by who may read all it cites. `forget_memory` forgets a note or a fact. The next purge
(`purge_retracted`, or the nightly one) deletes the text of a conversation forgotten whole and its sessions' rows from
storage, and with `AMPUP_MEMORY_PURGE_FORGOTTEN=on` that of single messages and notes forgotten too, but for what
[Deletion](security-model.md#deletion) lists as not erased yet, such as a note the server wrote from what someone typed.

### What it learned: `/lessons`

`POST /lessons` (also `/browse {"op": "lessons"}`) answers each learned lesson (an advice note: the caller's own,
`space: "mine"`, or the team's) with its trail, newest first. The console's Learned section reads it, and anything that
reports what the memory learned (a weekly digest) can read the same:

```bash
curl -s localhost:8080/lessons -d '{"since": "2026-11-06"}'
```

```json
{"reader": {"user": "amy@example.com", "everyone": false}, "people": ["amy@example.com"], "count": 1,
 "lessons": [{
   "key": "service-deployment/deploy-a-service-change-to-production", "space": "team", "owner": null,
   "category": "Service deployment", "situation": "Deploy a service change to production",
   "title": "Deploy a service change to production", "when": "…", "lesson": "## When\n…\n## Steps\n1. [how-to] …",
   "learned_at": 1794610311969569, "note_id": "16a4…", "status": "served", "evidence": {"served": 3, "helped": 2, "ratified": false, …},
   "learned_from": {"runs": 11, "right": 6, "wrong": 5, "people": 4, "more": 0, "hidden": 6,
     "trail": [{"id": "…", "kind": "run", "user": "amy@example.com", "question": "Deploy the search service",
                "at": 1794610300000000, "runs": 1, "right": 1, "wrong": 0, "outcome": "right", "by": "reward"}]},
   "served_in": {"sessions": 3, "people": 1, "helped": 2, "good": 2, "bad": 1, "more": 0, "hidden": 0,
     "trail": [{"id": "…", "user": "amy@example.com", "question": "Ship the payments hotfix", "at": 1794610400000000,
                "moment": "start", "harness": "claude-code", "applied": true, "helped": true, "outcome": "good",
                "by": "reward", "reward": 1, "prs": [], "ended_at": 1794610410000000}]}
 }]}
```

- `lesson` is the note as agents are served it (no item ids, no Evidence or Freshness), markdown; `title` is its
  heading. `status`: `served`, `held`, `withheld` or `not served`. A team lesson says whether it is `ratified` (by an
  admin, or backed by outcomes or people's responses and past the evidence bar: [advice](advice.md#ratified)), and,
  when outcomes or people don't back it yet, `needs_backing` with why; it is served either way.
- `learned_from`: the runs and sessions its situation was learned from (a session's graded requests count as runs of
  it). `served_in`: the sessions it was handed in since, `moment` where (`start`, `prompt`, `agent`, `next`, `fork`,
  `stuck`, `done`), and `helped` the judge's reading.
- `outcome`: `right`/`wrong` for a run, `good`/`bad`/`unclear`/`open` for a session. `by` says who said so, surest
  first: `pr` (what came of its pull requests), `person` (their rating, or their next message grading the request),
  `reward` (a reward given), `judge` (a model's reading).
- Each trail lists the caller's own runs and sessions, newest first, `limit` (12, at most 200) a side, `more` the rest;
  other people's are counted in the totals and `hidden`, never listed. An org's admins, reading the org's own memory
  where the org shows its people's activity (as `notes/` in `/browse`), read every person's own lessons and every
  entry in full; `person` narrows to one person's own (a member may name only themselves, else 400).
- `since` (µs, an RFC 3339 time or a date) keeps the lessons written at or after it; `key` reads one (404 if the
  caller may read no such lesson).
- Counted as the Advice page counts (`/browse {"op": "advice_usage"}`, which takes the same `days`, and a `person`
  under the same rule): `days` (1 to 3650; all when absent) counts only the runs and sessions asked in the last that
  many days, in the totals, the trails and `groups` alike; `as_usage: true` reads the notes `advice_usage` lists, the
  team's and the caller's own, or `person`'s own in their place, leaving out conversation situations' and merged
  situations' notes. The answer echoes `days` and `as_usage` as it applied them, so a caption never claims a window
  an older server ignored.

Every read is filtered by what the caller may see. A path or id that holds nothing the caller may see answers 404,
as if it didn't exist.

## Writing

| Route | Who | Body |
|---|---|---|
| `POST /ingest` | an org's `ingest` key, the operator, or `serve --local`'s caller on its own port | `{episodes: [{source, occurred_at (µs), acl, about?, index_text?, document?, replaces_source?, body}]}`, 1 to 500, up to 8 MiB, one commit |
| `POST /facts` | a caller who may read and write | `{facts: [{entity, predicate, value, quote, source_episodes, valid_from?}]}`, 1 to 500 |
| `POST /close` | a caller who may write | `{fact_id, reason, when?, acl?}` |
| `POST /forget` | the note's author | `{episode_id}`, or `{trace}`: one of your own transcripts whole, by its `/browse {"op": "open_traces"}` id |
| `POST /retract` | the operator, an org admin, or an ingest key for its own records | `{source_prefix \| source \| episode_id, except?, hold?}` |
| `POST /acl` | admin key | `{source_prefix \| source \| episode_id, acl}` |
| `POST /feedback` | a person who may read the fact | `{fact_id, signal: positive \| negative \| very_negative, reason?}` |
| `POST /traces/feedback` | a person who may read the trace, or the ingest key that sent it | `{trace_id, span_id?, value, note?}` on a trace or one of its spans, `{conversation_id, service?, value, note?}` on a session; `withdraw: true` in place of `value` |
| `POST /traces/sets` | a person who reads and writes this memory | `{op: "create", name}`, `{op: "add", set, trace_id, span_id?, expected? \| expected_label?, note?}`, `{op: "remove", set, trace_id, span_id?}` |
| `POST /traces/queues` | a person who reads and writes this memory | `{op: "create", name, rule?}`, `{op: "add", queue, trace_id, span_id?, note?}`, `{op: "next", queue, days?}`, `{op: "done", queue, trace_id, span_id?}` |
| `POST /traces/monitors` | the org's admins, signed in as themselves (no key) | `{op: "list"}`, `{op: "set_score_rule", name, check, value?, service?}`, `{op: "set_alert_rule", name, metric, over, window_hours?, service?, kind?, model?, prompt?}`, `{op: "delete_rule", kind: "score" \| "alert", name}`, `{op: "set_webhook", url}`, `{op: "delete_webhook"}`, `{op: "firings", days?}`, `{op: "evaluate"}` |
| `POST /traces/replay` | a person who reads the trace and writes this memory, signed in as themselves (no key, no viewer) | `{op: "open", trace_id, span_id}`, `{op: "run", trace_id, span_id, messages?, model?, params?: {temperature?, max_tokens?}}` |

- `/ingest`: an ACL must name its readers (empty or `*` is a 400). A record for a whole org names
  `group:<org>.all`. On `serve --local`, its one caller ingests into the memory it serves (a person bringing in
  their chat history or notes): there an empty ACL, or `*`, is everyone who reads that memory, as its notes are.
  Never on its keyed port. Every episode must be of a known [episode type](concepts.md#episodes); one bad record refuses
  the batch. `replaces_source: true` retires the source's other versions once the batch commits.
- `/facts`: each fact's quote (at least 12 characters) must occur in a cited episode, and every word of its entity
  and value (common words aside) must occur in the cited text. A fact sent again isn't stored twice: where its sender
  already has a current one they can read with the same entity, predicate, value, quote, tags and episodes (and the
  same `valid_from`, when one is sent), `fact_ids` gives that one's id and `committed` doesn't count it. Without a
  `valid_from`, a value sent again after another value of the same attribute began is stored, as the newest, unless
  the schema says the attribute holds `many`. Two identical requests at the same moment may both be stored, and
  facts stored twice before stay as they are.
- `/close` also ends the other current facts by the same author that say the same (`also_closed`). One that began at
  or after `when` stays current (`still_current`), as does the same fact sent by someone else.
- `/forget` re-ACLs the episode to an entry nobody holds; the ledger keeps the change. `episode_id` may be a passage id a
  search showed. A part of a session's conversation goes with the other parts that hold some of it, and a version of a
  conversation kept whole with its other versions. The session stays listed without what was read from its conversation
  (its name, outcome and pull requests, and its ask where that is in the part). A 503 with `retry_after_secs` says the
  episode is forgotten but the forget isn't finished: send the same request again. For part of a session's conversation,
  the server finishes a forget made on or after 28 December 2026 by itself if it isn't sent again.
- `/traces/feedback` is feedback on an application's traces (`/v1/traces`): `value` is `good`, `bad`, or a short
  label (the verdict a judge should have given, say), and `note` is masked as a span's text is. Each author has one
  say per span, trace or session: a later one replaces it, and `withdraw: true` takes it back. A trace the caller
  can't read answers as one never sent (404). An ingest key gives it on the spans it sent itself, for one of its
  application's users (`user`, an opaque id), and reads nothing back. `/browse {"op": "otel_feedback", "trace_id":
  ...}` (or `"conversation_id"`) reads what stands on a trace and its spans (or a session), and `{"op":
  "otel_feedback_traces", "days": 7}` lists the traces and sessions with feedback, each with how many say `good`,
  `bad` or another label (`relabelled`). Feedback is read by whoever reads every part of the trace (or session)
  its author read when giving it, and is erased when any of those parts is erased or expires. `conversation_id` is
  the session's id as the trace reads show it.
- `/traces/sets` keeps test sets made from traces. A set belongs to the org (or team) asked, and is named by its
  id or its name. An item is a reference to a trace or one of its spans the caller may read (one they can't read
  answers as one never sent, 404), with the output it should have given (`expected`, text, or `expected_label`, a
  short label) and a `note`; it holds no copy of the span. `/browse {"op": "otel_sets"}` lists the sets, `{"op":
  "otel_set", "set": ..., "limit": 100, "offset": 0}` reads one with each item's `input` and `output` as its span
  is stored now, and `{"op": "otel_set_export", "set": ...}` answers the same as JSON Lines (`jsonl`: a line an
  item, with `input`, `output`, `expected`, `trace_id` and `span_id`) for an evaluation tool. A reader gets, and
  is counted, only the items on traces they may read; an item goes when its trace is erased or expires.
- `/traces/queues` keeps queues of traces waiting for a person's feedback. A queue's `rule` says which traces
  enter: `{"kind": "judge"}` (the trace's kind, `ampup.trace.kind`), `{"service": ...}`, `{"error": true}` (a span
  failed), `{"judge": {"outcome": "dropped", "confidence_under": 0.7}}` (a judge call's span that says that
  `ampup.judge.outcome`, or an `ampup.judge.confidence` under that number: the item is that span), or several,
  which must all hold; with no rule it holds what `add` puts in by hand. Nothing runs in the background: the rule
  is evaluated on each read over the last `days` (1 to 30, 1 by default) and over the traces the reader may read.
  `next` takes the item that entered first and that nobody else took in the last 15 minutes, with its span's input
  and output. An item is done when feedback (`/traces/feedback`) stands on its span or trace, or when `done` says
  so. `/browse {"op": "otel_queues", "days": 7}` lists the queues with how many items wait and how many are done,
  and `{"op": "otel_queue", "queue": ..., "days": 7, "state": "waiting"}` lists one's items. Items on traces the
  reader can't read are left out and not counted.
- `/browse {"op": "otel_traces", "days": 7}` lists the traces the caller may read, each with its `session` (the id
  a span of it names as `gen_ai.conversation.id` or `session.id`; null where none does) and the traces it `links`
  to. With `"session": "<id>"` it lists that session's traces alone, oldest first, and `linked`: the traces outside
  the session that link to one of them or that one of them links to, and on from those. With `"q": "<words>"` it
  lists the traces whose row says them (in its trace id, service, root span's name, kind, session, or what its
  root says of it), of the whole window, where the list alone holds its newest 200. A row's `unfinished` says its
  trace may still be under way: its top span names a parent that has not come, or has no end. `{"op": "otel_trace",
  "trace_id": ...}` reads one trace's spans, its `session`, and `links.to`, the traces its spans link to (OTLP span
  links; a link's `ampup.link.kind` attribute says what it is, `caused_by` on a background job's root span); with
  `"linked_from": true` also `links.from`, the traces that link to it, and with `"spans": false` no span. A session
  lists, and a trace is linked with, only traces the caller may read: a link to any other is left out, of the
  linking span as it is read back too.
- Prompt versions: a model call's span says the prompt it was made from as `gen_ai.prompt.name` and
  `gen_ai.prompt.version` (Langfuse's `langfuse.observation.prompt.name` / `.version` and `langfuse.prompt.*` are
  read too). memstore's own calls say them: the name is the call site's (`extract.facts`, `decide.worth_fact`...)
  and the version is a short hash of the prompt's template, the fixed text it is made from, so it changes only when
  that text does. `otel_traces` rows and the `otel_trace` answer carry `prompts`, the versions their model calls
  say. `{"op": "otel_prompts", "days": 7, "service"?: ..., "name"?: ...}` lists each version seen in the window
  (1 to 30 days) with its `calls`, `errors`, `error_rate`, `mean_ms`, tokens, `cost`, `first_at`, `last_at`, and the
  feedback that stands on its calls (`good`, `bad`, `relabelled`, `bad_rate`): feedback on a call's span counts for
  that call's version, feedback on a whole trace once for each version called in it. Versions of one prompt are
  listed newest first. Every figure is of the calls the caller may read.
- `/traces/monitors` is an org's (or team's) trace monitoring, read and changed by its admins alone. A scoring rule
  is checked on each span as it is stored and each hit is a score (`source: "auto"`, the rule's name), on the span
  or its trace: `check` is `judge_confidence_under` (`value`, 0 to 1, against `ampup.judge.confidence`),
  `tool_failed`, `empty_reply` (a model call that answered nothing), `call_cost_over` (dollars), `cost_over` (a
  trace's model calls, in dollars) or `latency_over` (a trace's top span, in ms); `service` narrows it to one.
  Nothing is scored by a model, and a rule scores what arrives after it is set. `/browse {"op": "otel_scores",
  "trace_id": ...}` reads the scores on a trace and its spans, `{"op": "otel_scores", "days": 1}` lists the
  traces scored, and `otel_trace`'s answer carries `scores`: a score is read where its trace is, and goes when the
  trace is erased or expires. An alert rule fires when `metric` over the last `window_hours` (1 by default) is
  above `over`: `traces`, `errors`, `error_rate`, `calls`, `call_errors`, `p50_ms`, `p95_ms`, `tokens`, `cost`,
  `auto_scores`, `bad_feedback`, or `prompt_bad_rate` with `prompt` (how far the newest version's share of bad
  feedback stands above the previous version's). It counts what the admin who set it reads, while they are an
  admin, is checked every 5 minutes by the
  server holding the writer lease and on `evaluate` (the caller's own rules), and fires at most once a window. Each
  admin names their own webhook, and a rule is its author's alone to replace or delete (403 to any other admin). A firing is recorded, read by its rule's author alone (`firings`), and POSTed as
  JSON to the webhook that author set, if any: the rule, the figure, the threshold, when, and links, never a word
  of a trace. A webhook is https to a public address (on `serve --local`, http to this
  machine too), resolved and checked on each send, with no redirect followed; the URL is never logged.
- `/traces/replay` asks a model call from a trace again, as Studio's Replay does. `open` answers the call as its span
  carries it (`messages`: its system, user and assistant turns; `model`; `params`), what it answered then
  (`original`: reply, tokens, cost, latency), the models it may be asked on (`models`, `default_model`) and the caps.
  `run` asks it again, as the span carries it or with `messages` (`[{role: system|user|assistant, content}]`),
  `model` and `params` edited, and answers the new `reply`, `finish`, `tokens`, `cost`, `latency_ms` and the `model`
  that answered beside `original`. The model is the engine's own, on its configured provider (replay's
  `AMPUP_MEMORY_REPLAY`, the other roles' models, the org's or team's model settings, and on OpenRouter the models an
  agent run may ask for): a model not offered is a 400, and no key is taken from the caller. A run counts against the
  org's model allowance and stops with it (402) as the engine's own calls do, and is traced as a model call whose
  trace (`generic`) links to the replayed span (`replay_of`). Caps: 100 messages, 100,000 characters, 4,096 tokens of
  reply (the span's own cap, else 1,024, by default), a temperature from 0 to 2 (`null` for the model's own), and 10
  replays a minute for each person, one at a time (429). Tool calls in the messages are sent as their text, and no
  tools are offered. A span the caller can't read answers as one never sent (404); a span that is no model call is
  a 400. When the model fails, the answer is a 502 whose error is a fixed line for what failed and, where the provider
  answered, its HTTP status; nothing the provider said is passed on (the server's log has it). Nothing is stored
  but the call's own trace span and its count against the allowance.
- `/browse {"op": "otel_metrics", "days": 7, "by"?: "service" | "kind" | "model", "service"?, "kind"?, "model"?}`:
  series over the window (1 to 30 days), a point per day, or per hour for 2 days or less, each with `traces`,
  `errors`, `calls`, `call_errors`, `p50_ms`, `p95_ms`, `input_tokens`, `output_tokens`, `cost`, `auto_scores` and
  `bad_feedback`, and their `total`. Every figure is of what the caller may read.
- `/retract` hides an episode, and every fact citing it, for every reader on every branch at every time. The bytes
  stay until a purge (`ampup-memory org purge`). A retracted record written again stays retracted. An ingest key
  retracts one source, one episode, or a prefix that names a source family and something in it
  (`sentry:acme/api/`, not `""` or `sentry:`), within its own sources, and learns only how many. A prefix takes
  only what exists now.
- `{"source_prefix": "...", "hold": false}` is for a source that was removed and may be added back: it deletes
  the same, and a purge erases it, but the same record (source and body) written again later is current again.
  `hold` defaults to `true`; only a `source_prefix` may set it to `false`. A delete of an exact source or episode
  stays for good.
- A purge takes a record hidden so, or past its retention, only as it was when the purge started: what was written of it
  since stays, and is current if its time is. One whose text was stored within the last hour is too recent to judge: it
  stays hidden and is taken by a later purge. The purge is finished all the same; `left_for_later` in its answer says how
  many there are and `oldest_left_secs` how long ago the first of them was released or ran out of its retention. One that
  is sent again all the time with its old time waits for as long as that goes on.
- `/admin {"op": "forget_source", "org": "...", "source_prefix": "..."}` deletes the same from storage at once,
  however lately it was stored. Stop the source before running this; what it sends meanwhile may be removed too,
  even where the send was answered as saved.
- `/admin {"op": "session_delete", "org": "...", "id": "..."}` deletes one session by the id Traces lists it under,
  with the rest of its conversation: its records, its transcript and what its agent sent of it. Its person deletes
  their own and an org's admin anyone's in the org's own memory, not a team's (where the org shows its admins its
  activity); a service key deletes none. It is
  hidden from every read at once, nothing sent of it later is kept, and the next purge takes its rows from storage.
  Asked again after it stopped part way, it finishes.
- `/admin` `purge_retracted`, `forget_source`, `forget_repo_seeds` and `forget_user`, and
  `POST /tenants/{id}/users/{user}/forget`, answer 409 `{error, "code": "written_again", "finished": false, left_for_later}` where that many
  records were still being written again as they ran: run it again to finish it. A 200 is a finished one, with
  `left_for_later` from a purge too (above).
- A forget that stopped as its org was deleted, or made again, meanwhile answers 409 `{error, "code": "org_gone", "finished": false}`.
  One that another run finished meanwhile answers 200 and says so in `changes`; its counts are what it deleted itself.
- Adding someone (`add_member`, `add_to_team`, `invite`) whose forget isn't done answers 409
  `{error, "code": "forget_unfinished"}`: run the forget again if it isn't running any more, then add them. `sync` leaves
  them out, names them in `left_out` (`{user, why}`) and applies the rest.
- Those and the other deletes answer 503 `{error, "code": "index_left"}` where what they found to delete is erased from
  the tables and only the old search index is left, because an update of it was still running or a file of it couldn't be
  deleted. Its files may hold some of the text until they are deleted too. No search shows erased text from it. A server deletes it at its
  next index round (every 5 minutes) and builds it again at the round after; until then, about 8 minutes and longer for a
  large memory, searches read the tables and may be partial. Nothing has to be run again unless no server is running, and
  running it again is safe. From a purge it also has `left_for_later` where records were written again as it ran, or
  their text was stored within the last hour: those stay stored and hidden, and a later purge takes them.

### Counting what authors forgot

`/admin {"op": "count_forgotten", "org": "..."}` (`ampup-memory org count-forgotten <org>`; the operator only, not an org's
admins) counts the records their authors forgot whose text is stored, in the org's own memory and in each team's
(`scopes`, each `scope: "org"` or `"team"`, no team named). It changes no memory and opens no stored text (the call is
noted as any other `/admin` call is), and answers numbers only: no id, name or text.

- `forgotten`: `{records, bytes}` of those whose newest version was hidden by the author it names; `kinds`, the same by
  kind (`message_block`, `transcript_part`, `session_record`, `trace_copy`, `note`, `other`); `last_7_days`, those
  forgotten since then; `oldest`, when the first was.
- `kept`: what no one may read either and isn't in `forgotten`, by why: `session_mark` (says that a conversation was
  forgotten, and nothing of it), `server_note` (a note the server wrote from what its author typed), `last_block` (a
  block of messages with no later version), `trace_copy` (a copy sent as spans, not forgotten together with a record in
  `forgotten`), `by_server`, `by_other` (hidden by the server, or by someone else than its author), `waiting` (a new
  version waits for an owner's approval), `hidden` (sent for no one to read, or withdrawn), `owned_scope` and `cant_tell`
  (nothing says whether it was forgotten or a new version waits, in a memory that has or had owners, or where that can't
  be told), `unclear` (its versions don't agree on who hid it).
- `no_text`: records no one may read whose text isn't stored. `facts` and `facts_last_7_days`: single facts forgotten
  whose row is stored; `sentences`, the sentences saved with them. `log_rows`: rows of the answer log that cite a record
  in `forgotten`, or that a later row of the same session replaces.
- `texts_listed`, `tables_read`: what the count read. Each memory costs one listing of all its stored texts, a page at a
  time, and up to seven tables read whole or in part, so run it when the server is quiet.

`not_counted` says in words what the numbers leave out: a person's profile versions that name a forgotten record, since
only their text says so.

With `AMPUP_MEMORY_PURGE_FORGOTTEN=on` a purge erases what `forgotten` counts
([Deletion](security-model.md#deletion)), and nothing of `kept`.

What a purge takes already (deleted at its source, past its retention, or of a conversation forgotten whole) isn't
counted. A memory that can't be read whole is an error, never a smaller number.

## Admin and operations

| Route | What it does |
|---|---|
| `POST /admin` | Directory and settings ops as JSON: `create_team`, `invite`, `set_settings`, `get_schema`, `set_schema`, `learn_advice`, `audit`, `retention`, `forget_user`, `export_org`, `snapshot`, `check_directory`, `orgs` (the operator's: every org with its member count, admins and Auth0 org, in one call answered from the directory, `{orgs: [{org, members, admins, auth0_org}]}`), `show {org, fields}` (only those fields of the org's view, as `show` gives them to the caller, from the directory: no usage, and answered by the server asked, never the org's cell), `standing {org}` (what `show`'s limits say, from the directory: `{org, limits: {monthly_model_tokens, max_episodes, expires_at}, expired}`, to whoever `show` gives them), `transcripts {org, team?, user?, harness?, session?, since?, offset?, limit?}` (an org admin's, or the operator's, never a key's, unless the org set `transcripts_admins` or `activity` false: its members' session transcripts, newest first, `{transcripts: [{author, harness, session, repo, document, parts, first_at, last_at, conversations}], total, next_offset}`, no text), `transcript {org, team?, harness, session, user?, from?}` (the same callers: one person's transcript of a session, its parts in order from entry `from`, about 8 MB a page, `{author, harness, session, repo, document, parts: [{from, episode_id, sent_at, bytes}], text, next_from}`), `conversation {org, id, full: true, from?}` (a logged session with the whole transcript of the conversation it ran in as `full_transcript`, in `transcript`'s shape, or null with `full_transcript_why`; with `chain: true`, alone or with `full`, where its work was carried from agent to agent, `chain`: `{app, session_id, repo, members: [{app, session_id, holds, last_at, resumed_at?, from?, stopped?, checkout?, parts, conversations}]}`, its author's own sessions in the order each took the work up and no text, to the readers `full` has; `member: {app, session_id}` with `full` reads that session of the chain in its place, and none that isn't of it); each transcript read is in the org's audit (`read`, path `/admin transcripts` or `/admin transcript`, `of` whose), `advice_as {org, user, question, at?, team?, max_chars?, format?, procedures?}` (an org admin's, or the operator's, never a key's, unless the org set `notes_admins` or `activity` false: what `POST /advice` with no session would answer `user`, a member the directory holds, for `question`, now or as memory stood at `at` (an RFC 3339 time or a pin, as `x-memstore-at`), their own notes and own advice included, plus the notes they kept that bear on it as their session's first ask hands them: `{situation, advice, skills, own_situation?, shortlist?, advice_scope?, leads?, remembered_for_you, team_shared, org, user, scope, at}` (`advice_scope` is what `/advice` calls `scope`, the other scope a line came from); read only, no session opened and nothing recorded as served; each ask in the org's audit as `read`, path `/admin advice_as`, `of` the member and the `question`), …; `"dry_run": true` where it applies |
| `POST /closure` | Push a user's group changes or disable them (admin key) |
| `POST /team`, `DELETE /team` | Replace or clear a team csv on every server (admin key) |
| `POST /installations` | Register which org owns a connector installation (admin key) |
| `POST /digest/preview` | A person's weekly digest, sending nothing: `{person?, week?}` (`last` by default); the caller's own, or an org admin's for a member |
| `GET /digest/unsubscribe?t=…`, `POST /digest/unsubscribe` | A digest's unsubscribe link: the page asks; a POST (`t=…`, `subscribe=on` to subscribe again) changes it, one-click (RFC 8058) too |
| `GET /metrics` | Prometheus text; the admin key only on the public port, or anyone on `AMPUP_MEMORY_METRICS_PORT` |
| `GET /.well-known/oauth-protected-resource` | The identity provider and CLI client id, for OAuth sign-in (RFC 9728): `?org=` names an org's own provider; a server with no sign-in of its own names its one org with a provider unasked |

The CLI's people commands (`ampup-memory org`, `team`, `member`, `apikey`, `audit`) call `/admin` when signed in. On
`serve --local` the one caller is its org's admin: an op without `org` acts on the org served, and the directory's,
operator's and dream ops are refused. See [security-model.md](security-model.md#who-a-caller-is).

## Errors

- 400 for a malformed body, with a reason. On the row routes (`/search`, `/query`, `/episode`, `/document`), a mistake
  in a request of one `data` row is a 400 too; in a batch, or in `calls`, it is that row's `{"error": …}`.
- 401 without a credential the server accepts, answered before the body is read; 403 when the caller may not do this here, with a reason code
  (`not_member`, `as_denied`, …).
- 404 for anything the caller may not see.
- 429 with `Retry-After` past the caller's rate limit (a batch costs a token per item) or past its requests in
  flight at once (64).
- 503 for advice with no routing model, from `/ready` during warm-up, and with `Retry-After: 1` when the server is
  at its connection or in-flight cap. Also, with `Retry-After`, for a save to send again: the memory was deleted and
  made again while it was being saved, or the server can't tell whether it landed. Sent again, it is a new save. An MCP
  tool says it as an error with `retry_after_secs` in `_meta`.
