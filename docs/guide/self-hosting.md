# Self-hosting

AmpUp Memory stores everything in Apache Iceberg tables in a catalog you choose, over object storage you own. The
server is one binary, `ampup-memory serve`. Search indexes are Lance datasets derived from the tables.

## Catalogs

`AMPUP_MEMORY_PLATFORM` picks the catalog. Every non-local platform but `aws` speaks the Iceberg REST catalog protocol;
an adapter only supplies the address, auth and storage properties.

| `AMPUP_MEMORY_PLATFORM` | Catalog | Settings |
|---|---|---|
| (`serve --local`) | a JSON catalog file under one directory | `--local [DIR]`, default `~/.ampup-memory` |
| `local` | in-memory catalog over a local warehouse | `AMPUP_MEMORY_WAREHOUSE` |
| `rest` | any Iceberg REST catalog (Apache Polaris, the Iceberg REST fixture, …) | `AMPUP_MEMORY_REST_URI`, `AMPUP_MEMORY_WAREHOUSE`, `AMPUP_MEMORY_REST_PROPS` |
| `gcp` | BigLake metastore Iceberg REST over Cloud Storage | `GCP_PROJECT`, `GCS_BUCKET` |
| `aws` | AWS Glue Data Catalog over S3, with the credentials AWS's default chain finds (EKS Pod Identity, IRSA, an instance role; no key is set for memstore) | `S3_BUCKET` (or `AMPUP_MEMORY_WAREHOUSE`, `s3://<bucket>[/<prefix>]`), `AWS_REGION`, `GLUE_CATALOG_ID` (another account's catalog) |
| `snowflake` | Snowflake Horizon Iceberg REST, vended credentials | `SNOWFLAKE_ACCOUNT`, `SNOWFLAKE_DATABASE`, `SNOWFLAKE_ROLE`, `SNOWFLAKE_PAT` |
| `databricks` | Databricks Unity Catalog Iceberg REST | `DATABRICKS_HOST`, `DATABRICKS_CATALOG`, `DATABRICKS_TOKEN` or `DATABRICKS_CLIENT_ID` + `DATABRICKS_CLIENT_SECRET` |

Storage is resolved per table location: `gs://`, `s3://`, `abfss://` (Azure Data Lake Storage Gen2) and `file://`.

On a `file://` disk a server replaces a table's file by writing the new one in the table's `.writing` folder and renaming
it, so that no server finds it half written. That holds once every server that shares the disk does so (after v0.2.56):
update them together. What a server that stopped leaves in that folder is deleted by the next purge, or by the next server
to use the table once it is 10 minutes old.

On `aws` each scope's namespace is a Glue database named `memory_<scope>` (`memory_system`, `memory_org`,
`memory_user_<id>`), a table's files are under `<warehouse>/<database>.db/<table>`, and a commit is Glue's
`UpdateTable` with the `VersionId` the commit was checked against, which Glue refuses when the table changed since.
Keep the warehouse in a general purpose bucket, not an S3 table bucket: a table bucket's unreferenced file removal,
on by default, deletes objects no snapshot references (after 3 days, then 10 more as noncurrent), and episode bodies
and the search index are such objects. `AWS_ENDPOINT_URL` points Glue and S3 at a stand-in (moto, LocalStack) for a
local run.

Nothing on `aws` needs a key or a model outside the account: `AMPUP_MEMORY_EXTRACT=bedrock` signs its Bedrock calls
with the pod's role when `AWS_BEARER_TOKEN_BEDROCK` is unset, and every chat model role (extraction, compiling,
advice, judging, grading, routing, dreaming) goes through that backend. Embeddings run in the process (the image
carries the model), and decisions, which are OpenAI's or OpenRouter's alone, stay off, so their callers match by word
overlap.
A secret variable can also be given as a file: `<VAR>_FILE` (for mounted secrets) where the code reads it that way
(`SNOWFLAKE_PAT`, the `DATABRICKS_*` credentials).

On BigQuery or Snowflake, the same tables are readable by their own engines.

### Laptop: `serve --local`

```bash
ampup-memory serve --local                 # ~/.ampup-memory, http://127.0.0.1:8080
ampup-memory serve --local ./store org 8090   # another directory, scope and port
ampup-memory service install                 # or keep it running in the background (cli.md)
```

- `DIR/warehouse` holds the tables, `DIR/index` the search index, `DIR/embeddings` the embedding cache, and
  `DIR/catalog.json` names each table's current metadata file, so a restart picks up where it stopped.
  A shared table that can't be opened stops the start, and the message names the table and its metadata file. Put
  the file back from a backup of `DIR`.
- No Docker, no catalog service, no sign-in. Every request reads as one caller in group `local` (or the groups
  given after the port). It binds to 127.0.0.1 and refuses to start if `AMPUP_MEMORY_SERVE_BIND` names anything else;
  requests whose `Host` or `Origin` isn't this machine are refused.
- Look at your memory: open `http://127.0.0.1:<port>/studio/` (or run `ampup-memory studio`). The Studio is built
  into the binary; one built from source without Node.js says how to build it in
  (`npm --prefix clients/studio ci && npm --prefix clients/studio run build`, then `cargo build` again). Other servers don't serve it.
- To share one local server between agents on a VM, run it as a container with API keys: [on-prem.md](on-prem.md).
- One process owns a directory at a time. Commands with `--local DIR` (`schema set`, `runs load`, `compile`,
  `advice`, `extract`, `load`, …) need the server stopped.

#### Sources `serve --local` reads by itself

`ampup-memory sources add github OWNER/REPO [--since DATE] [--dir DIR]` names a repository in `DIR/sources.json`.
The server reads that file every minute and each source every 10 minutes, with the token this machine already
holds (`GITHUB_TOKEN` or `GH_TOKEN` in the server's environment, else `gh auth token`; a public repository is read
with none, at GitHub's lower rate). The token is never stored. Each issue and pull request is written as of its last
update (source `github:OWNER/REPO#N`, the hosted connector's format) through the same path as `/ingest`, readable by
the server's groups. The first read goes back 30 days unless `--since` says otherwise; later reads start an hour
before the newest change read (the cursor in `DIR/sources-state.json`), and once a day four days before it, since
GitHub lists a few records under an earlier time than they show. What's held already as sent isn't written again. `sources list` shows each source's records read, last read and last error; `sources remove` stops
reading one (what it read stays).

`ampup-memory sources add github-prs OWNER/REPO` reads the same list but keeps only the merged pull requests, each
read whole through GitHub's GraphQL API, in the hosted GitHub PR connector's format: one episode for the pull
request (source `github:OWNER/REPO#N`: description, files changed, reviews, discussion) and one for each review
thread a person started (`github:OWNER/REPO#N/thread/ID`: file and line, resolved or outdated, the diff hunk, the
comments), dated at the merge. Each replaces its source's earlier versions, so a pull request read before it merged
is replaced by its merged version. Bots' pull requests, reviews and comments, and threads a bot started, are left
out; to leave out a review bot of your own that posts from a person's account, set
`AMPUP_MEMORY_GITHUB_REVIEW_BOT` to how its review bodies start. GraphQL needs a token, even for a public
repository. A pull request GitHub can't give whole, twice, is written as the issues list shows it. A round stops
early, and goes on next round, when GitHub says to wait or fewer than 100 of its hourly points are left. With both
`github` and `github-prs` on one repository, `github` leaves merged pull requests to `github-prs`.

`ampup-memory sources add git PATH [--since DATE] [--dir DIR]` names a local repository instead: the path is kept as
its work tree's top directory, absolute. The server reads it with the `git` on this machine (`PATH`, else
`/usr/bin`, `/opt/homebrew/bin` or `/usr/local/bin`): no network, no token. Each commit reachable from the checked-out
`HEAD`, merges left out (a merge's diffstat repeats its parents'), is one episode: its message, author, date and the
files it touched with lines added and removed, never the diff itself. Its source is `git:OWNER/REPO@SHA` when the
`origin` remote is on GitHub (about `repo:OWNER/REPO`, as the GitHub source writes it, and the pull request a
squash-merged subject ends with, `(#N)`), else `git:DIRNAME@SHA`. The first read goes back 30 days unless `--since`
says otherwise; later reads take only the commits after the last one read (`CURSOR..HEAD`), at most 5,000 a round.
If that commit is gone (rewritten history, then garbage collection), the next read starts from `--since` again, and
what's held already as sent isn't written again. Commits later rebased away stay in memory beside their rewrites.

`ampup-memory sources add gitlab GROUP/PROJECT [--since DATE] [--dir DIR]` names a GitLab project, under any number
of subgroups. The token is `GITLAB_TOKEN` in the server's environment (a personal, group or project access token
with the `read_api` scope); a public project is also read with none. It is never stored. GitLab is `GITLAB_URL` (or
`AMPUP_MEMORY_GITLAB_URL`), else `https://gitlab.com`; one server reads one GitLab. Each issue and merge request is
written as of its last update (source `gitlab:GROUP/PROJECT#N` for an issue, `gitlab:GROUP/PROJECT#!N` for a merge
request): title, description, state and author, without comments. Confidential issues are left out, since the
server's groups may read what GitLab wouldn't show them; one made confidential after it was read stays in memory.
Issues and merge requests keep a cursor each, read as GitHub's is. A server a session starts by itself gets
`GITLAB_TOKEN` and `GITLAB_URL` from that session's environment; the background service has neither, but carries
`AMPUP_MEMORY_GITLAB_URL`. Studio's links to these records open gitlab.com.

`ampup-memory sources add linear WORKSPACE/TEAM [--since DATE]` names a Linear team: the workspace's URL key, as in
its address, and the team's key (`acme/ENG`). The server reads it with a personal API key in its environment,
`LINEAR_API_KEY` (from Linear's settings, Security & access); the key is never stored, and a key for another
workspace, or one that can't see the team, is refused with the reason in `sources list`. Each issue is written with
its comments (people's, not bots') and the merged GitHub pull requests linked to it (source
`linear:WORKSPACE/ENG-123`, the hosted connector's format), and written again as a new version, retiring the last,
whenever that text changes. Later reads start an hour before the newest change read; a new comment or a linked pull
request counts as a change to its issue. A server a session starts by itself gets `LINEAR_API_KEY` from that
session's environment; the background service doesn't (no key goes into its file), so run `serve --local` with the
key set to read Linear.

`ampup-memory sources add sentry ORG/PROJECT [--since DATE] [--dir DIR]` names a Sentry project. The
token is `SENTRY_AUTH_TOKEN` in the server's environment, else the file `AMPUP_MEMORY_SENTRY_TOKEN_FILE` names, else
the one `sentry-cli login` keeps in `~/.sentryclirc`; it needs to read the project, its issues and their events (a
personal token or an internal integration's; an organization token made for uploading releases can't). It is never
stored. Sentry is `SENTRY_URL` (or `AMPUP_MEMORY_SENTRY_URL`, or `url` in `~/.sentryclirc`), else
`https://sentry.io`: set it for a self-hosted Sentry, or to `https://de.sentry.io` for an organization in the EU.
Each issue is written as it stands (source `sentry:ORG/PROJECT/issues/ID`, an `incident` episode in the hosted
connector's format: status, counts, releases, error, stack and activity), and its new version retires the one before.
The first read lists the issues with events since `--since`; later reads start an hour before the newest event read,
and once a day 14 days back, for an issue resolved, ignored or assigned with no event since. An issue is written
again when its state changes (status, assignee, comments, title, culprit, level), or, for new events alone, at most
once a day, so a busy issue isn't written every round. A server a session starts by itself gets
`SENTRY_AUTH_TOKEN` and `SENTRY_URL` from that session's environment; the background service has neither, but it
carries `AMPUP_MEMORY_SENTRY_TOKEN_FILE` and `AMPUP_MEMORY_SENTRY_URL` and reads `~/.sentryclirc`.

`ampup-memory sources add skills OWNER/REPO [--dir DIR]` reads a repository's `SKILL.md` files from its default
branch's tree each round, with the token `github` uses. Each is a version of the document
`repo-skills/OWNER/REPO/<path>` (source `github:OWNER/REPO#skill/<path>`), written again only when its blob changed.
A session's skill uses are read from its transcript as it ends; `/skills/review` (`list`, `get`, `review`) grades a
skill by what came of those sessions and the votes on `skill:<name>` (`/feedback`), and `review` revises it now, as
the nightly window does, writing the revision under `skill-proposals/` for the skill's readers (`list` with `proposed: true` lists only the skills that
have one). A file removed from the repository stays in memory.
The nightly maintenance window revises skills by itself (the skills' dream, after the facts' dream, whether or not
that is on), in every org that doesn't set `skill_review` false: each imported or repository skill with new evidence
since its last revision (three sessions that used it, one that failed, a new vote against it, or the skill changed), at
most 10 a scope a night within 10 minutes. Each is two calls to the learning model: one reconciles the sessions that went wrong against what shows why
(an error, the person's correction, a reward's reason, a vote's reason) and notes what went right; the other turns
that into operations on the skill's rule ledger (add, reword, merge, refute, amend), each citing the sessions it rests
on, which code applies. The revision keeps the skill's own text and adds a section of what was learned. A revision
waits for a person: the memory's admins, or whoever imported the skill. They approve it (`/skills/review {op: approve}`),
edit its text first (`{op: edit, at, text}`), or reject all of it (`{op: reject, at}`), which leaves the skill as it
was. An imported skill is served revised once approved, and its last approved revision while a newer one waits
(`{op: undo}` serves it as imported again); a repository skill's
revision can become a pull request where a connector opens them (the hosted console's GitHub connector): on its own
where the org turned that on, else once an admin approves it. The org's own ingest
key lists what to open (`connector_list`) and says what came of each (`pr`: open, merged, or closed with the
reviewers' reason, which the next revision is told so it doesn't propose the same again). A revision rests on the
sessions it was drawn from: forgetting any of them takes it away at once, and that night's pass keeps the rules that
rest on the others alone. `ampup-memory dream <scope> --skills [--dry-run]`
runs a pass by hand.

`ampup-memory sources add slack CHANNEL [--since DATE] [--dir DIR]` reads a Slack channel (its name without `#`, or
its id) the same way, with a bot token from a Slack app you make in your own workspace, `SLACK_BOT_TOKEN` in the
server's environment. Each message, and each reply in its threads, is written as its own episode in the hosted
connector's format (source `slack:CHANNEL_ID:#name:TS`, type `slack_thread`, about `channel:`, `thread:` and
`slack_user:`), with people's names in place of their ids. A round reads what was posted since five minutes before
the last round started (those five minutes are sent again, as the same episodes), and looks 14 days further back
for threads with a reply since (a reply to a thread started longer ago is missed). Joins, topic changes and
messages with no text are left out.

To get the token:

1. Open api.slack.com/apps (signed in to Slack), **Create New App**, **From a manifest**, pick your workspace and
   paste this (read-only scopes; no events, no socket mode):

   ```json
   {
     "display_information": {
       "name": "AmpUp Memory",
       "description": "Reads the channels you add it to into your own AmpUp Memory. Read-only."
     },
     "features": {
       "bot_user": { "display_name": "AmpUp Memory", "always_online": false }
     },
     "oauth_config": {
       "scopes": {
         "bot": [
           "channels:history",
           "channels:join",
           "channels:read",
           "groups:history",
           "groups:read",
           "users:read"
         ]
       }
     },
     "settings": {
       "org_deploy_enabled": false,
       "socket_mode_enabled": false,
       "token_rotation_enabled": false
     }
   }
   ```

2. **Create**, then **Install to Workspace** and **Allow**. Under **OAuth & Permissions**, copy the **Bot User OAuth
   Token** (`xoxb-…`).
3. Give it to the server, never to a file or the command line: `export SLACK_BOT_TOKEN=xoxb-…` in the shell that
   runs `serve --local`. A server a session's start brings up gets it from the agent's environment. The service
   (`ampup-memory service install`) doesn't carry it into its unit file: on macOS run
   `launchctl setenv SLACK_BOT_TOKEN "$SLACK_BOT_TOKEN"`, on Linux
   `systemctl --user set-environment SLACK_BOT_TOKEN="$SLACK_BOT_TOKEN"`, then `ampup-memory service restart`. It
   lasts until you log out, and every program started in that login session from then on sees it too; where that's
   too wide, run `serve --local` in a terminal with the token exported there instead.
4. Add channels: `ampup-memory sources add slack general`. The app joins a public channel by itself; a private one
   needs `/invite @AmpUp Memory` in it first.

Slack's rate limits are waited out as it asks (`Retry-After`). Keep the app to your own workspace (don't distribute
it): Slack reads history far more slowly for apps installed in other workspaces outside its Marketplace.

### Any Iceberg REST catalog over S3

This is the configuration the repository's catalog tests run (Apache Iceberg's REST fixture on MinIO,
`crates/memstore/tests/fixtures/rest-catalog/`):

```bash
docker compose -f crates/memstore/tests/fixtures/rest-catalog/docker-compose.yml up -d --wait

AMPUP_MEMORY_PLATFORM=rest \
AMPUP_MEMORY_REST_URI=http://localhost:18181 \
AMPUP_MEMORY_WAREHOUSE=s3://memstore/warehouse \
AMPUP_MEMORY_REST_PROPS='s3.endpoint=http://localhost:19000;s3.access-key-id=admin;s3.secret-access-key=password;s3.region=us-east-1;s3.path-style-access=true' \
AMPUP_MEMORY_INDEX_URI=s3://memstore/index \
AWS_ACCESS_KEY_ID=admin AWS_SECRET_ACCESS_KEY=password AWS_REGION=us-east-1 \
AWS_ENDPOINT=http://localhost:19000 AWS_ALLOW_HTTP=true \
ampup-memory serve org 8080
```

`AMPUP_MEMORY_REST_PROPS` takes `key=value;key=value` catalog and storage properties (a REST catalog's `credential`
and `scope` for OAuth, `s3.*` for storage). The search index reaches S3 through the `AWS_*` variables.

Results on REST catalogs (from the catalog tests):

- Apache Iceberg's REST fixture 1.10 (JDBC catalog, S3FileIO) on MinIO: every flow passes, including forget and
  org delete leaving no object of the removed memory in the bucket.
- Apache Polaris 1.8 as shipped refuses two things a table rewrite needs (`ALLOW_TABLE_LOCATION_OVERLAP`,
  `DROP_WITH_PURGE_ENABLED`). With both flags on, every flow passes. Without them, `users forget` and `org delete`
  refuse up front and change nothing.

### GCS, S3, Azure

Point the catalog's warehouse at a bucket (`gs://…`, `s3://…`, `abfss://<filesystem>@<account>.dfs.core.windows.net/…`)
and `AMPUP_MEMORY_INDEX_URI` at a durable location. GCS is reached with `GCP_ACCESS_TOKEN` when set, else application
default credentials; S3 with the standard `AWS_*` credentials and `AWS_ENDPOINT`, `AWS_REGION`.

On AWS, one CloudFormation stack installs everything (an EKS Auto Mode cluster, the bucket, an HTTPS URL, the org
and its first admin): [tools/deploy/aws/cloudformation](../../tools/deploy/aws/cloudformation/README.md). Setup steps
for other clouds (Terraform, Cloud Run, Kubernetes manifests) are not part of this guide yet.

## People and sign-in

An engine with no sign-in of its own (no `AMPUP_MEMORY_OIDC_ISSUER`, no Auth0) signs people in through its org's own
identity provider: asked where to sign in without an org named, it names the one org that has a provider, so
`/ampup-memory:login <engine>` and `ampup-memory-client join <engine>` need only the engine's address. Setting up the
org, its provider, teams, group mapping and members from the CLI: [customer-hosted-admin.md](customer-hosted-admin.md).

## Model providers

Extraction, compiling, advice, judging, routing and dreaming all call a model through one provider
(`AMPUP_MEMORY_LLM`). OpenRouter is the default; Amazon Bedrock, Vertex AI, Snowflake
Cortex, Anthropic, and any OpenAI-compatible API (OpenAI, vLLM, Ollama) are direct options for requests that must
stay in a cloud or on a machine. See [configuration.md](configuration.md#models).

```bash
# a local model through Ollama
AMPUP_MEMORY_LLM=ollama AMPUP_MEMORY_LLM_MODEL=qwen3 ampup-memory serve --local
```

## Several servers on one catalog

Any number of servers may share a catalog.

- **Liveness.** Use `GET /health` or `/healthz` to check the HTTP listener. A live server may still be starting.
- **Readiness.** Route traffic only after `GET /ready` returns 200. The server must load the sign-in directory
  and disabled users where configured, the ledger and the served scope. A serving replica must also check
  the embedding provider, fact and passage indexes, advice maps and skill lines, session log and extraction data.
  This covers the served scope, a dedicated cell's org, and scopes with recent commits (in the last seven days). Idle or explicitly
  skipped scopes can still load on demand. Workers skip read-side warm-up. Studio page caches are filled in the
  background after readiness. A live chat model call isn't required.
- **Slow startup.** Required reads retry with backoff up to 30 seconds. Past 5 minutes the
  server logs a warning and keeps the pod out of rotation. During startup, pods return 503 with
  `Retry-After: 1` for direct traffic. An all-in-one engine on loopback outside Kubernetes can wait up to this
  interval before returning 503. Check the server log if startup stalls. For rolling deployments use `maxUnavailable: 0` and
  room for a surge replica so the previous server stays available. A failed cold start without an older
  replica leaves traffic unavailable until the dependency recovers.
- **A missing table file.** When the storage says that the metadata file of one org's table isn't there, the server
  starts and serves every other org. In that org, what needs the table is refused: over HTTP with a 503, and by an MCP
  tool with an error that says when to call again. A server that starts without one of the tables an org's memory is
  built from (`episodes`, `facts`, `fact_quotes`, `fact_closures`, `episode_retractions`, `retention`, `governance`,
  `schemas`) refuses the whole org. One that was running goes on searching it, unless the table is `schemas`. No empty
  table is made in its place. The log names the table, at once and then every hour, and
  `memstore_orgs_missing_a_table` counts such orgs by table. The server looks for the file every 30 seconds, so once
  you put it back from a backup the org is served again without a restart. Session records that couldn't be written
  are held in the server's memory until then, and lost if it stops first. Deleting the org works meanwhile.
- **One writer.** Background writing (extraction, compiling, advice learning, session sweeps, index updates) runs
  on one server per catalog at a time: the holder of a lease kept beside the system tables. A commit is refused
  once the lease is lost. `AMPUP_MEMORY_WRITER_LEASE=off` skips it, for a catalog no other server shares. Alert on
  `sum(memstore_writer_lease_held) == 0` for 5 minutes.
- **Freshness.** A read is answered from what the server holds. Once that is `AMPUP_MEMORY_MAX_STALENESS_MS` (1000) old,
  a read refreshes it in the background, so a server in steady use sees another server's saves and deletes about a
  second later. After a quiet spell the first read can be up to a minute behind (six times the setting, if that is
  longer), and the reads after the refresh are current. A read waits for fresh rows only on a cold cache, right after
  the server's own write, or once what it holds is older than that minute.
- **Stopping.** On SIGTERM a server answers `/ready` with 503 but keeps answering for
  5 seconds, then finishes in-flight requests for up to 60.
  A Kubernetes `terminationGracePeriodSeconds` must cover both plus about 30 seconds.
- **Behind a load balancer.** With sign-in (`AMPUP_MEMORY_CALLER_IDENTITY=token`), set `AMPUP_MEMORY_PUBLIC_URL` to the
  URL people reach; a server listening beyond loopback won't start without it. Keep `AMPUP_MEMORY_API_KEYS` the same
  file on every server (each reads it again within 2 seconds of a change), and `AMPUP_MEMORY_HEADER_TIMEOUT_SECS`
  (660) above the balancer's idle timeout. The connection and in-flight caps are per server.
- **Throughput.** Every commit is one compare-and-set on the ledger table: about 1 to 2.5 commits a second under
  contention. Batch writes (`/ingest` takes 500 episodes a commit; `/runs` takes 1,000 runs) where throughput
  matters.

## Maintenance

- Every commit expires its table's snapshots past the newest 10. `ampup-memory maintain <scope> [keep]`
  does it at once.
- Rewrites (table and ledger compaction, scheduled purges, dream passes) run only in a nightly window,
  `AMPUP_MEMORY_MAINTAIN_WINDOW` (default `02:00-06:00 America/Los_Angeles`; `always` or `off`), one scope at a time.
  Each scope's turn logs one `maintenance: {…}` line of counts.
- `ampup-memory compact-ledger [--dry-run] [--local DIR]` compacts the ledger at once; the window does it up to
  100,000 data files and asks for the command past that
  (`memstore_ledger_compaction_cli_needed`).
- `AMPUP_MEMORY_COMPACT=off` stops every compaction, by night and by day.
- Deletion never waits for the window: forget and retract take effect on request.

## Backup and restore

Back up, together and at one point in time:

- the warehouse: every scope's namespace with its data, metadata and episode bodies;
- the `memory_system` namespace: `ledger` (without it nothing is visible), `directory`, `directory_snapshot`,
  `audit`, `key_usage`;
- the catalog's own record of tables (for a REST catalog, its database);
- outside the catalog: `AMPUP_MEMORY_API_KEYS`, the disabled-users file, and `AMPUP_MEMORY_SECRET_KEY`.

Not the search indexes: servers rebuild them (`ampup-memory index <scope>` at once). Take the backup with servers
stopped, or from a storage snapshot taken after the catalog's, since commits land in the tables first and the
ledger last. A backup holds what was deleted after it: apply forgets and deletes to backups too, or expire them.

## Observability

- **Metrics.** `/metrics` is Prometheus text. Serve it on its own port with `AMPUP_MEMORY_METRICS_PORT=9464` (expose it
  to the scraper only), or read it on the public port with the operator's admin key. Labels come from fixed sets:
  route templates, statuses, reason codes, the directory's orgs. Useful series: `memstore_http_requests_total`,
  `memstore_http_request_seconds`, `memstore_studio_read_seconds` (the Studio's reads by op and org),
  `memstore_auth_refusals_total`, `memstore_index_freshness_lag_seconds`,
  `memstore_store_commit_failures_total`, `memstore_extraction_backlog_episodes`, `memstore_model_tokens_total`,
  `memstore_model_cache_total`, `memstore_writer_lease_held`, `memstore_directory_blocked`,
  `memstore_background_panics_total` (by `job`: background work that panicked, counted as a failed round while the rest
  goes on; above 0, look for `ERROR background` in the log).
  `memstore_index_update_silent_seconds` (how long the search index work under way has done nothing) and
  `memstore_index_updates_given_up_total`: at 30 minutes it is given up, so that it keeps no other org's waiting, and
  that org is left out for 30 minutes, then longer each time, up to 4 hours. A worker (`AMPUP_MEMORY_ROLE=worker`)
  that gives up twice with no update finished in between stops with an error, to be started again. Alert on the first
  above 900, or on any rise of the second.
  `memstore_side_writes_given_up_total` (by `table`): writes of usage totals, traces, scores and advice scripts given up
  after 5 seconds because the directory couldn't be read or their org was being cleared.
  `memstore_background_silent_seconds` (by `loop`: how long that background loop's round under way has shown no sign of
  life, 0 while it waits for its next) and `memstore_background_stuck_total`: at an hour the log says which loop, and
  what it was working on, and a worker stops with an error, to be started again. It goes on from what is committed.
  Any other server only says so. Alert on the first above 1800, or on any rise of the second.
  Where the time goes, by stage only: `memstore_search_stage_seconds` (stages overlap, so they don't add up to a
  search's time) and `memstore_write_stage_seconds`; `memstore_search_rows_read_total` (index rows searches read from
  storage) and `memstore_write_searchable_seconds` (from a commit to the first state reads are served from that holds
  it).
- **Slow requests.** A request taking a second or longer is logged with its route and time.
  Every advice call and every MCP request is logged once with the caller's app and outcome.
- **Errors to Sentry.** Set `SENTRY_DSN` (and `SENTRY_ENVIRONMENT` other than `local`) to report 500s and panics.
  No DSN is compiled in. Crash reports, there and in the log, carry the location, not the message.
- `ampup-memory support-bundle --engine <url> [--admin-key-file F] [--logs-file F]` writes a redacted diagnostics
  bundle to a directory and sends nothing.

## Caps

- `AMPUP_MEMORY_MAX_EPISODES` caps the episodes a deployment holds across every org; a write past it answers 403
  `{"cap_reached": true}`. Reads go on.
- Workspaces take `--max-episodes`, `--max-facts` and `--max-index-bytes`.

## Telemetry and the control plane

The engine can enroll with a control plane (`ampup-memory deployment enroll`) and then send counts-only telemetry. It
sends nothing unless enrolled; `AMPUP_MEMORY_TELEMETRY=off` sends and writes nothing. `ampup-memory telemetry schema` prints
the contract, and `GET /telemetry` (admin key) shows exactly what would be sent. The hosted control plane and
its onboarding wizard are not part of this repo, and the `ampup-memory agent` deployment agent is not documented here.

## Testing

```bash
cargo test                                  # local in-memory catalog, servers inside the test process
cargo test --test it <file>::               # one file's flows (crates/memstore/tests/it/ is one test binary)
```

The REST-catalog flows in `crates/memstore/tests/it/rest_catalog.rs` run against the fixture above with
`source crates/memstore/tests/fixtures/rest-catalog/env.sh`; without `AMPUP_MEMORY_TEST_REST_URI` they skip.
