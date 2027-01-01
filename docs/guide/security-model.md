# Security model

## Principles

- **Your catalog, your storage.** Memory is Iceberg tables in a catalog and bucket you run. The search index is
  derived from them and rebuildable.
- **Isolation by namespace.** Each org, team and user scope is its own namespace. A team's memory is isolated from
  the rest of its org by the catalog, not by a filter.
- **A fact is as private as its sources.** A reader sees a fact only if they may read every episode it cites.
  Skills, notes and dream decisions follow the same rule: they are readable by exactly the audience of what they
  were made from.
- **Text is data.** Every prompt fences source text off with a line derived from the text's own SHA-256, and says
  to ignore what the text asks. Facts must quote their source verbatim.

## Who a caller is

`AMPUP_MEMORY_CALLER_IDENTITY` picks how callers are identified. It takes a comma-separated list; the first source
whose credential a request carries decides, and a credential that source refuses is refused, never tried on the
next.

| Value | Callers |
|---|---|
| unset | No identity: every request reads as one principal with the groups `serve` was given. `serve --local` works this way and binds to 127.0.0.1 only. |
| `token` | API keys (`msk_…`), signed JWTs, and people's ID tokens from an OIDC provider (`AMPUP_MEMORY_OIDC_ISSUER`, `AMPUP_MEMORY_OIDC_AUDIENCE`). |
| `google` | Google ID tokens behind Cloud Run IAM, or people through Identity-Aware Proxy (`AMPUP_MEMORY_IAP_AUDIENCE`). |
| `snowflake` | The Snowflake user who made the request, inside Snowpark Container Services. |

JWTs: keys from `AMPUP_MEMORY_JWT_JWKS_URL` (RS256 by `kid`, refetched on rotation), `AMPUP_MEMORY_JWT_PUBLIC_KEY` (RS256
PEM) or `AMPUP_MEMORY_JWT_SECRET` (HS256). The algorithm comes from the key source, never the token. Claims are
configurable (`AMPUP_MEMORY_JWT_ISSUER`, `_AUDIENCE`, `_ORG_CLAIM`, `_GROUPS_CLAIM`, `_USER_CLAIMS`). A token whose
`email_verified` is false is refused.

Emails compare case-insensitively everywhere; other ids are exact.

With `token` identity, set `AMPUP_MEMORY_PUBLIC_URL` to the server's public URL: sign-in discovery and every 401's
`WWW-Authenticate` name it, never a request's `Host` header (which the caller sets). A server that listens beyond
loopback refuses to start without it.

`serve --local`'s one caller owns the data directory it serves, so it is the admin of the org it serves (an org
scope, `default` unless named) and of no other: `/admin`'s ops on that org's memory work for it (people's activity,
advice ratify and trail, branch diff and merge, owners, reviews, conflicts, schema, offboarding), and an op that
names another org or team, changes the directory (members, teams, keys, settings), is the operator's or runs dream
jobs is refused, saying so. Any other server that identifies no one refuses every `/admin` op. A local server answers
only requests addressed to 127.0.0.1, localhost or [::1] (`Host`, and `Origin` when a browser sends one), so a page
that rebinds its own domain there is refused; of browser pages it answers only one it served itself (`Origin` is
exactly `http://` + `Host`), whatever `AMPUP_MEMORY_ALLOWED_ORIGINS` lists. A page of any other origin, another port on
the machine included, can't drive it. The origins that variable lists (a browser extension's) reach the keyed port
(`--keyed-port`) only, where every request carries one of the org's reader or writer keys.

An app on the machine that serves several people from one local server names the person on each request in
`x-memstore-user` (their email, and no other tenant header), on the local port only (the keyed port refuses it). The
request is then that person's: they read as `user:<email>` alone, so what is theirs and what is stored for everyone
who reads the memory (`*`), never another person's notes, profile or About you, nor what is kept to the local caller's
groups (its sessions). What they remember is theirs alone unless they say `for` "team" or give an ACL. The local
caller's own notes are stored as `*` there (it is one caller), so they reach every named person: serve an app's people
from a server of their own, not the one your coding agent remembers with. They reach `/search`, `/query`, `/episode`, `/document`, `/remember`, `/forget`, `/mcp`,
`/sessions*`, `/advice`, `/runs*` and `/me`, never `/admin`, `/ingest` or the Studio's data, and name no team or scope.
The header is the app's word, as any request on that port is the owner's: it keeps the app's people apart, and is no
boundary against another program on the machine.

`ampup-memory identity check` reports what `serve` makes of the environment and exits non-zero when a part fails. Run
it in a deploy's smoke step.

## ACLs and groups

An episode's ACL is a short flat list: `*`, `user:<id>`, `group:<id>`, `role:<name>`. A caller's groups (teams,
roles, accounts, channels) are flattened by your systems. Visibility is a roaring bitmap per ACL entry over episode
ordinals, so a membership change rewrites one caller's groups and no episode.

- `POST /acl` (admin key) changes the ACL of every episode under a source, a source prefix or an id: the change feed
  of a source (a Slack channel going private). Readers it leaves out lose those episodes, and the facts citing
  them, on their next read.
- `POST /closure` (admin key) pushes a user's group changes, or disables them (`"disabled": true`), on every server
  sharing the catalog within a second.

## Orgs, teams and people

One catalog holds orgs; each org holds teams. People belong to several orgs and teams and **select** which memory
they read. The server checks the selection against their memberships on every request.

```bash
ampup-memory create-org acme --admin alice@acme.com
ampup-memory join https://memory.example.com              # Alice signs in
ampup-memory org init                                     # a memory profile: what acme does, what never to keep
ampup-memory create-team sales
ampup-memory invite --email bob@acme.com --team sales     # or --file people.csv
```

- `invite` sends no email: it prints the `ampup-memory join` and `claude mcp add` lines to share.
- `org sync people.csv [--dry-run] [--keep-absent]` makes the org match an IdP export.
- An org can connect its own identity provider (`ampup-memory auth setup --provider google|okta|entra|oidc …`,
  `--require` to make it the only sign-in that counts there: not the server's provider, a gateway, an app's JWT or a
  keys-file key; services use the org's own keys), map provider groups to teams (`auth map-group`) and admit verified email
  domains (`auth domain add`). A sign-in through an org's own provider counts in that org only.
- Every URL the server fetches for an org's provider must be https and resolve to public addresses only; loopback,
  private, link-local (including the cloud metadata service) and CGNAT ranges are refused, and the connection is
  pinned to the checked address.
- A provider's client secret is sealed with `AMPUP_MEMORY_SECRET_KEY` (AES-256-GCM, 32 bytes) before it reaches the
  directory. Keep the same key on every server that shares a catalog.

Every directory change is a row in `memory_system.directory` with who made it and when. Changes commit by
compare-and-set; of two racing creates of one name, exactly one succeeds.

## Service accounts (API keys)

```bash
ampup-memory apikey create --name dash --team sales                    # a reader of acme/sales
ampup-memory apikey create --name feed --role ingest --sources slack:   # writes Slack episodes only
ampup-memory apikey create --name ci --role recorder                    # records runs as a member it names
ampup-memory apikey list
ampup-memory apikey revoke dash
```

| Role | May |
|---|---|
| `reader` (default) | Read its org's (or team's) memory. |
| `writer` | Also `remember_memory`. |
| `ingest` | Only write: `POST /ingest`, `remember_memory`, and retract its own records. Refused on every read. May be held to source prefixes. |
| `directory` | Manage the org's members and teams (a SCIM bridge). Touches no memory; can't promote or remove admins. |
| `recorder` | Record runs, rewards, advice and sessions **as a member** named in `x-memstore-as`, on those routes only. |

- The key (`msk_` and 256 random bits) is made on your machine and printed once. The server stores only its
  SHA-256.
- A key reads the memory everyone in its scope may read; it holds no groups.
- A revoked key is refused within 5 seconds on every server; an expired one at once.
- Give each connector its own key with the least role it needs.
- `x-memstore-as` is refused (403) on every route but `/runs`, `/runs/reward`, `/advice`, `/sessions*` and `/mcp`,
  and from any caller but a recorder key. The named email must be a member the directory holds.

## Personal keys

A member makes a key of their own for a script or an app that isn't an MCP client:

```bash
ampup-memory apikey create --personal --name laptop --role writer   # expires in 90 days unless --expires
ampup-memory apikey list                                             # a member sees their own keys
ampup-memory apikey revoke laptop
```

- Requests made with it are the member's: it reads what they read (their teams and their own notes included) and,
  as a `writer`, writes as them. It is `reader` or `writer`, of the whole org (no `--team`), and expires within
  365 days.
- Only the member makes it, signed in as themselves: not an admin for someone else, and not with another key. They
  or an admin revoke it.
- It never administers: an admin's personal key reads as a member, and `/admin` refuses it.
- It reaches the member's memory routes only: `/me`, `/doctor`, `/search`, `/query`, `/episode`, `/document`,
  `/browse`, `/facts/list`, `/advice/list`, `/remember`, `/forget`, `/sessions`, `/sessions/end`,
  `/advice`, `/runs`, `/runs/reward`, `/feedback`, `/traces/feedback`, `/traces/sets`, `/traces/queues`, `/pin` and
  `/mcp`. Anything else is 403
  (`personal_key_route` in the audit). `x-memstore-as` is refused as for every key but a recorder's.
- Removing the member from the org revokes it; disabling them refuses it.

## Notes, sessions and sharing

- A person's notes and run traces are readable by them alone, but for `advice_as` below. Their coding sessions' whole transcripts (kept unless
  the org sets `transcripts: false`) are theirs too, and their org's admins read them through `/admin` alone
  (`transcripts`, `transcript`, `conversation` with `full`), each read audited with whose it was; an org turns that off
  with `transcripts_admins: false` (or `activity: false`). No search of the memory, extraction,
  profile or advice reads them. Their turns are searched by the person alone (`/turns/search`, `/turns/read`,
  `search_sessions`), and handed on to the agent they open next by them alone (`/turns/resume`, `resume_session`:
  the sessions one piece of work was carried through are linked by ids kept in the parts themselves, so a link goes
  when its part does, and only the caller's own sessions are followed),
  in an index of their own: the caller's sign-in says whose, never the request. An org
  that opens its traces (below) opens none of that: each member still searches their own alone.
- Whoever operates the server can read an org's transcripts too: AmpUp's staff on the service AmpUp hosts, your own
  operator on one you host. Reading or exporting the text of someone else's transcript through the server or its CLI
  is recorded in the audit log with who read it, whose it was and when (an operator's in the operator's view,
  `ampup-memory audit --operator`, not in the org's). A list of sessions, with their titles and opening words, is not.
  An open trace's row (below) names its author only where the org's admins may read transcripts.
- An org made to publish traces (`open_traces: true`, which only the operator sets; its admins may set it false) shows
  each member's transcripts to every member signed in as themselves, never to a key (the operator's admin key included): read only, with no author, and
  with email addresses and home directories' names masked. Secrets are redacted as in every transcript; names, code
  and anything else a session said are not. Only its author (or a forget by an admin) deletes one. What an app
  appends to a session with `POST /turns` is never shown: it stays its author's alone. A sign-up
  service's provisioner key may let people into such an org without an admin, one plain member at a time, never
  one an admin removed. A Claude Code session a member's own trace key sends (their personal ingest key, over
  OpenTelemetry) while the setting is on is opened the same way, as its conversation: never the account, organization or
  machine its spans name, nor the spans themselves, which stay the member's. What a memory's own tools
  answered in it is left out, as in a kept transcript. Whose it is comes from the key, not from
  the spans. No advice is learned in the org, whatever its `advice` setting says.
- Their notes and own advice reach their org's admins (and the operator) one way: `/admin {"op": "advice_as"}`, the
  advice the member would be served for a question, now or as memory stood at a time, as they would be served it.
  It is a read only (no session, nothing recorded as served), only for a member the directory holds, and each ask is
  in the org's audit naming whose advice it was and the question asked. An org turns it off with `notes_admins:
  false` (or `activity: false`).
- What a user tells an agent reaches teammates only once at least three distinct people have said the same thing,
  as one sentence built from words all their notes share, naming no one ([mcp.md](mcp.md)).
- Starter memory (a repo's agent instructions) goes into the person's own memory, so a hostile checkout can't reach
  teammates.
- Advice learning reads every rewarded run in a scope, so only an org's admins start it. Anyone who may record runs
  can steer what a note says ([advice.md](advice.md#trust)).
- A session in an org's advice holdout (`advice_holdout`) is handed nothing from memory, the person's own notes
  included ([advice.md](advice.md#holdout-arm)). It is an experiment's control, not an access rule: what the agent
  asks for itself (`search_memory`, `get_episode`) still reads what that person may read.

## Audit log

```bash
ampup-memory audit --org acme                                  # last 24 hours
ampup-memory audit --org acme --since 7d --kind refusal --json # change | signin | refusal | key | use | read
```

It records access changes, sign-ins (first per hour per org), every 401 and 403 with a reason code, and per-key
reads and writes per hour. Only the org's admins (signed in as people) and the operator's admin key read it.
Nothing a caller types is stored: routes are templates, reasons are codes, ids are cleaned, and tokens, keys,
queries and memory are never written. Servers buffer events and append them every minute
and on shutdown. A server that didn't hear whether an append landed may append it again, so the same line can
appear twice.

## Deletion

```bash
ampup-memory org export acme --out ./acme-export      # org admins, or the operator
ampup-memory users forget carol@acme.com --org acme   # delete what she wrote, and remove her
ampup-memory org purge acme                           # delete from storage what was retracted or aged out
ampup-memory org clear acme --confirm acme            # the operator only; empties its memory and keeps the org
ampup-memory org delete acme --confirm acme           # the operator only; no undo
```

- **Forget** removes the person from the org and its teams, then deletes every episode they authored, every fact
  citing one, and their quotes and closures, by rewriting each table so nothing is left in any snapshot, or in any file
  a snapshot named.
  A note, message, question, session or vote of theirs still being saved is refused, and its sender told that nothing
  was saved, also if they are invited again before it ends. What they save once they are back is kept. Someone can be
  added to the org again once their forget is done; one that stopped is run again first.
  The search indexes are dropped and rebuilt. A tombstone records who forgot whom and how much went, never what.
  What their machines sent of their agents' usage goes too, and so do the traces and logs their own personal keys sent
  over OpenTelemetry, by a key revoked before as well.
- **Removing** a member (`ampup-memory member remove`), or disabling them, deletes nothing: what they wrote stays the
  org's, their sessions the server hadn't saved yet among it, until someone forgets them. They can be forgotten once
  removed too.
- **What forget can't find:** memory that doesn't name its author (episodes ingested from Slack, calls, email or
  a CRM, and traces the org's own ingest key sent, though to that person alone). Those go with the source's own deletion
  (`POST /retract`) and a purge.
- **Purge** deletes from storage what `POST /retract` hid and what aged out under retention.
  `set_settings {purge: true}` has the nightly window do it once hidden for `AMPUP_MEMORY_PURGE_GRACE` (7 days).
  A record hidden with `"hold": false`, or past its retention, may be written again while a purge runs, and is then
  kept (with a time inside the retention). One whose text was stored within the last hour waits, hidden, for a later
  purge. On Google Cloud Storage and Azure the store itself refuses to delete text put again; on S3 and in a local
  directory the purge looks once more just before each delete, so text written again in that instant can go with the
  old. Sending the record again with a newer time stores its text again.
- **The search indexes** hold the same text as the stored notes and facts. What was deleted or forgotten is hidden in
  search as everywhere else, and its text leaves the indexes with the purge: what someone forgot themselves, only where
  `AMPUP_MEMORY_PURGE_FORGOTTEN` is on.
- **What people forgot themselves** is hidden at once, and its text stays stored: an operator can restore it. With
  `AMPUP_MEMORY_PURGE_FORGOTTEN=on` a purge erases it too, and a restore is possible until then, not after. A scheduled
  purge takes what was forgotten `AMPUP_MEMORY_PURGE_GRACE` ago, one by hand takes everything but texts stored within the
  last hour (`left_for_later` in its answer: run it again an hour later).
  - What goes: the text, the facts and quotes drawn from it, the answer log's rows that cite it, a profile version that
    names it, and the search indexes, which are built again. A fact that cites someone else's record too goes with it, and
    is drawn again from the other if that one is read again. A single fact someone forgot goes as well; the sentence
    saved with it, which keeps the same words from being served again, stays until the note it was in is erased.
  - What dreaming suggested about a forgotten note goes with it, whatever this setting: the suggestion is shown to no one
    from the forget on, and its text is deleted by the next purge. One the person had applied is taken back without that
    note: the note it wrote goes, and the others it had put aside are theirs again. A note they saved again or changed
    since stays, and the answer names it. A suggestion about a note past its retention is deleted too, by the next night,
    and what the person had applied stays as it is: forgetting another of the notes it was about, later on, leaves the
    note it wrote, which is theirs to forget as well. A change dreaming made or suggested to a team task note goes the same
    way once a version of the note it quotes, or a team rule it names, is deleted: shown to no one from then on, and
    deleted by the next night. The task note stays as it is.
  - What stays: one row that says who forgot the record and when, which keeps the same text out if it is sent again. A
    note's source, document and subjects are cleared from it, so it says nothing of the note but its author. One of a
    conversation still says which conversation and which messages. The tables' older versions, which held the rest, go
    with the rewrite. The audit log, and a delete by source, keep the source they were given.
  - A record is erased only where it is shown that its author forgot it. Kept, and counted by why in
    `count-forgotten`: one hidden by someone else or by the server, one whose new version waits for an owner's approval,
    and, of records forgotten before commits said so, those in a memory that has or had
    [owners](../design/ownership.md) or where that can't be told. A record sent with the reader a forgotten one has
    (`user:forgotten@memstore.invalid`) counts as forgotten by its sender if it is from before then.
  - Not erased yet: notes the server wrote from what someone typed (`server_note`), whose text keeps the same note from
    being written again, and a block of messages forgotten whole by its episode's id (`last_block`), whose text alone says which
    messages those were.
  - A delete by the exact source still covers a record erased this way. A server from before this does not know that:
    turn the setting on once every server on the catalog runs a version that has it.
- **Files no table names:** a save that is interrupted can leave a file that never became part of a table, and that file
  can hold text from the save that stopped. No read reaches it, and a forget or a purge doesn't open or delete it. Both
  answer with `leftover_files`, how many such files their tables held when they began, saves under way included; it is
  absent where they couldn't all be counted within 10 seconds, and the audit doesn't carry it. The nightly window counts
  those older than 7 days (`memstore_unnamed_files_counted_total`), and with `AMPUP_MEMORY_DELETE_UNNAMED_FILES=on`
  deletes the data files and manifests among them. On or off, its log line says how many that is at most
  (`would_delete`, in all and by table), and how many stay in tables with too many (`left_over_a_quarter`, by the rule below). A forget or
  a purge then also answers `leftover_by`, the day the window should have deleted them by: those tables go first, and
  the audit says when that is done. A table that can't be read whole, or where over a quarter and more than 20 of the
  data files are unnamed, is left as it is, and no day is
  given for it. The count and the deletion look at a table's data and metadata files. The stored text of a note whose
  save was cut short before its record was written isn't among them. `org delete` and a team's purge delete both with
  the tables.
- **Clear** deletes all of an org's memory, its teams' too, and keeps its people, keys and settings. It is for an org
  nobody is using while it runs: what is written to it meanwhile may outlive the clear, and may go with it, even where
  its sender was told that it was saved. Run it again to clear what is there then.
- **Delete** goes over the org's tables again until none is left, and only then says it is done. A save still on its way
  makes none of them again: it is refused, and its sender told that nothing was saved.
- **Stored texts:** the nightly window also counts each memory's stored texts against its records, both ways: texts older
  than 7 days that no record names, and current records whose text isn't there. It logs numbers only, with an `ALERT`
  line when a record has lost its text (`memstore_stored_texts_counted_total`), and changes nothing. A memory where
  nothing changed has no turn most nights and isn't counted then: `memstore_stored_texts_scopes_total` says how many
  were counted and how many skipped, so no loss found doesn't mean every memory was checked.
- A forget, a purge or a delete waits up to 75 seconds for an index update of that memory to stop, rewrites the tables,
  waits as long again if it has to, then deletes its search indexes until none of their files are left. Where the update
  is still running, only the index is left: the caller is told, the audit says unfinished, searches read the tables, and
  the server deletes the index at its next index round (every 5 minutes) and builds it again at the round after: about 8
  minutes until searches are complete, longer for a large memory. A caller that hangs up doesn't stop any of
  them.
- **Delete** deletes the files of every table of the org's namespaces and drops the tables, then its rows in the ledger, audit and key-usage
  tables, then whatever is left in the folders of its namespaces, its teams' too. Nobody can make an org of that name
  until it is done. A write still under way then fails and takes back the text it had stored. A server stopped in the
  middle of such a write can leave that text behind: run the delete again, which an org already deleted allows while its
  name is free. Where the server can't look in the folders (a catalog with a layout it doesn't know, credentials lent for
  one table at a time, or no lease), the answer and the audit say so, with why (`folder_not_checked`): delete what is
  under the org's folders in the bucket by hand. A team's purge answers the same.
- Every step skips what is done, so a stopped forget or delete is finished by running it again.
- A record written again while a forget, a purge or a delete by source runs goes too: the tables are rewritten again
  for it, a few times at most (a purge keeps one deleted with `"hold": false`, which is current again). One still being
  written then is left for the next run. The answer is a 409 with
  `"finished": false` and how many are left (`left_for_later`), and the audit says unfinished: stop what sends them and
  run it again. The nightly window goes over the tables once and leaves the rest to the next night, and says so in the
  audit. What is sent as one ends can land after it, and is in neither its answer nor the audit's count: a record
  deleted for good stays hidden, and the next purge (the next night, where the nightly window purges) deletes its text;
  one deleted by source is a new record again.
- Before the first forget or delete, the server checks the catalog can rewrite and purge tables, and refuses with
  nothing changed if it can't (for example Apache Polaris without `ALLOW_TABLE_LOCATION_OVERLAP` and
  `DROP_WITH_PURGE_ENABLED`).
- The model-call cache, the embedding cache and backups keep what they hold after a forget. A deployment that must
  erase leaves the caches off, or clears them, and expires backups within the period it must.
- **Exported model calls** stay where they were sent. With `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` set, the server sends
  that tool each model call it makes, prompt and reply included, and those can hold text someone later forgets. No
  forget, purge or org delete here reaches that copy: delete it in the tool, or have it expire there. Where the tool is
  an AmpUp Memory server, the copy is the receiving org's: it goes with a delete by its source or a retention rule
  there (sources start with `otel:`), then a purge, or with that org. No setting exports the calls without their
  prompts and replies: leave the endpoint unset to export none, or name the orgs to export with
  `AMPUP_MEMORY_TRACE_ORGS`.
- **The server's log** can name a forgotten record. A forget can log who forgot it and parts of its source name, the
  last part included (`mcp:…:note:…:pricing`). That part can be the writer's own words. Other lines name sources too,
  some of them whole. No forget, purge or org delete changes the log: whoever runs the server sets how long it is
  kept.

## Retention

```bash
ampup-memory org retention acme                                        # show
ampup-memory org retention acme slack:=90d slack:C-legal:=forever =2y  # set (replaces the old policy)
ampup-memory org retention acme --team a1 --clear
```

An episode follows the rule with the longest matching source prefix and is kept when none matches. Age counts from
`occurred_at`. No rule keeps less than a day. An episode past its age is gone for every reader at once, with every
fact citing it; loosening the policy brings back what is still stored until a purge.

## Personal identifiers (opt-in)

With `pii: true` on an org or team, text written from then on has card numbers (Luhn-checked), US social security
numbers, IBANs (mod 97) and international phone numbers replaced by `[card]`, `[ssn]`, `[iban]`, `[phone]` before it
is stored. Emails and names are not touched. It is a safeguard against identifiers pasted as usually written, not
against someone hiding one on purpose.

## Rate limits

`AMPUP_MEMORY_RATE_LIMIT=60/min:120` (rate and burst) gives each caller a token bucket, an ingest key ten times as much,
keyed by what authenticated them. Over the limit: 429 with `Retry-After`. Buckets live in each server's memory, so
with N replicas a caller gets up to N times the limit. The operator's admin key and unauthenticated callers (who get
no further than 401) aren't limited; put a per-address limit at the load balancer. A batch costs its items: a
`/search` or `/query` with 100 rows costs what 100 requests would.

A request's body is read only once its headers prove who sent it: without a credential, or with one the server
refuses, it is answered 401 unread. Past 4096 open connections or 1024 requests under way on a port a
request is answered 503, and past 64 of one caller's 429, both unread and with `Retry-After: 1`; `/ready` and
the health probes are always answered. `AMPUP_MEMORY_HEADER_TIMEOUT_SECS` closes connections slow to send their
headers ([configuration.md](configuration.md)).

## Operating rules

- Keep the `memory_system` namespace writable by the servers and the operator alone: whoever can write it can
  write directory changes.
- Directory changes carry a format version. A server that meets a newer one, or an op it doesn't know, stops
  folding the directory: it signs no one in, refuses directory changes, answers `/ready` with 503, logs
  `ALERT directory: …` and sets `memstore_directory_blocked` to 1. Upgrade readers before writers: ship the code
  that reads a new change version before the code that writes it.
- Directory snapshots are sealed with `AMPUP_MEMORY_SECRET_KEY`. A server starts from a snapshot without reading the
  log before it only if its own key sealed it; any other snapshot is checked against the log, and one that doesn't
  match is refused with an alert (`memstore_directory_snapshot_refused_total`).
- `/metrics` labels come from fixed sets the server owns; no user, key, token or raw path is ever a label.
- Known gaps: Entra's groups overage (a token over its group limit carries none) and Google ID tokens carry no
  groups, so those callers get none.
