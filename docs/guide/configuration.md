# Configuration

Everything is configured from the environment. Defaults are in parentheses. Per-org and per-team settings, set
with `ampup-memory org settings <org> [--team <team>] --<setting> <value>` or `/admin {"op": "set_settings"}`, win
over the server's variables where both exist; a team's setting wins over its org's.

A blank value is an unset one. A value that can't be read (`AMPUP_MEMORY_EXTRACT_PARALLEL=lots`) stops the server at
start, with the variable's name and what it takes. A variable that is no longer a setting is named once at start, and in
`ampup-memory doctor`, with what holds now; one that kept something from happening stops the server instead, saying what
to set.

## Server

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_PLATFORM` | The catalog: `local`, `rest`, `gcp`, `aws`, `snowflake`, `databricks` ([self-hosting.md](self-hosting.md)). Not needed with `serve --local`. |
| `AMPUP_MEMORY_WAREHOUSE`, `AMPUP_MEMORY_REST_URI`, `AMPUP_MEMORY_REST_PROPS` | The `rest` (and `local`) catalog. |
| `AMPUP_MEMORY_GLUE_DATABASE_PREFIX` | With `aws`: what each Glue database's name starts with (or `AMPUP_MEMORY_GLUE_DATABASE_PREFIX_FILE`, a file that holds it), so two installs can share an account. |
| `AMPUP_MEMORY_INDEX_URI` | Where search indexes live: a path, `gs://…`, `s3://…` (`~/.cache/memstore/index`). |
| `AMPUP_MEMORY_INBOX_TABLE` | On Google Cloud, the BigQuery table (`project.dataset.table`) `remember_memory` writes to. Unset: the tool isn't offered there. |
| `AMPUP_MEMORY_SERVE_BIND` | The address to listen on (127.0.0.1). `serve --local` refuses anything else. |
| `AMPUP_MEMORY_PUBLIC_URL` | The server's public URL (like `https://memory.example.com`), named in sign-in discovery and every 401's `WWW-Authenticate`; never taken from a request's `Host`. With `token` identity a server that listens beyond loopback refuses to start without it. |
| `AMPUP_MEMORY_CALLER_IDENTITY` | How callers are identified: unset, `token`, `google`, `snowflake`, or a list ([security-model.md](security-model.md)). |
| `AMPUP_MEMORY_METRICS_PORT` | Serve `/metrics` on its own port. |
| `AMPUP_MEMORY_ROLE` (`all`) | What a server of several on one catalog does: `serve` answers requests and leaves background writing and index builds to a `worker`, which answers none; `all` does both. |
| `AMPUP_MEMORY_CELL` (`default`), `AMPUP_MEMORY_CELL_MAP`, `AMPUP_MEMORY_CELL_URLS` | Orgs split across deployments on one catalog: this server's cell, which cell holds an org (`{"acme": "big"}`; one not named is the default cell's), and where the default cell forwards a request for another's org (`{"big": "http://memstore-big"}`). |
| `AMPUP_MEMORY_CONSOLE_URL` | The console that links in mail and in the doctor's report open. Unset: the control plane the deployment enrolled with, if any. |
| `AMPUP_MEMORY_MAX_STALENESS_MS` (1000) | How stale a cached read may be before a background refresh. A read waits for fresh rows once its own are six times that old, a minute at least: that also bounds how long memory deleted on one server can still be read on another. |
| `AMPUP_MEMORY_CATALOG_REFRESH_SECS` (300) | How often the catalog connection is rebuilt for fresh tokens. |
| `AMPUP_MEMORY_STORAGE_REQUESTS` (64) | Object-store requests in flight per process. |
| `AMPUP_MEMORY_MEMORY_BYTES` | The memory the process may use, in bytes, which its caches are sized by (its container's limit, else none): decoded tables a quarter of it and 3 GiB at most, decoded facts 15% and 2 GiB, writes being taken in 5% and 256 MiB at least. |
| `AMPUP_MEMORY_STUDIO_PRELOAD` (on) | Load what Studio and searches read ahead of the requests for it: Studio's pages after a start, scopes read in the last half hour every 20 s, recent readers' pages every 4 minutes. `off` loads each as it is asked for, which suits a small machine. What was kept before a deletion is always dropped, and recent readers' pages made again without it, `off` or not. Readiness is unchanged. |
| `AMPUP_MEMORY_WARM_SKIP` | Orgs a start never loads ahead, comma-separated, a trailing `*` matching any ending (`e2e_*`): their first read loads them. |
| `AMPUP_MEMORY_BACKGROUND_CATALOG_READS_PER_MIN` (0) | Catalog loads background work may make a minute, to share a catalog's quota among servers; 0 for no limit. |
| `AMPUP_MEMORY_WRITER_LEASE` | `off` skips the writer lease (one server per catalog only). |
| `AMPUP_MEMORY_WRITER_LEASE_IDENTITY_BUCKET` | The one bucket the server may reach with its own cloud identity to keep the writer lease, where the catalog's credentials can't write there: a `gs://` or `s3://` bucket's name, or `<filesystem>@<account>.dfs.core.windows.net`. Unset: none. |
| `AMPUP_MEMORY_MAX_EPISODES` | The most episodes the deployment holds, across every org and team. A write past it is refused; reads still work. Unset: no cap. |
| `AMPUP_MEMORY_RATE_LIMIT` | Per-caller token bucket, e.g. `60/min:120`; none unless set. An ingest key gets ten times it. A batch costs a token per item. `off` also lifts the limit on the sessions memstore's hook client may start for one person (6 a minute after a burst of 20), past which a start is answered that it isn't recorded and that agent's session goes without memory. |
| `AMPUP_MEMORY_APPEND_TURNS=1` | Take the messages apps append to a person's sessions (`POST /turns`, [http-api.md](http-api.md#your-own-sessions)). Off by default and for trying out: each append is a commit of its own, held to a quarter of the catalog's update rate. Don't turn it on against a hosted catalog until appends no longer commit one by one: while other writes are busy, few or none land. Leave it off where people's own sessions are kept: `/forget {trace}` leaves appended messages, and `/turns/forget` doesn't yet take what a coding agent's hooks keep of a session elsewhere. |
| `AMPUP_MEMORY_HEADER_TIMEOUT_SECS` (660) | How long a connection may take to send a request's headers, idle keep-alive ones too. Keep it above the load balancer's idle timeout. `off`: no limit. |
| `serve --local --keyed-port PORT` | Also listen on 127.0.0.1 at this port for callers with one of the org's reader or writer keys only, for a front proxy on this machine to forward to. A request there without a valid key is refused (401), never taken as the local caller. Reader and writer keys are never the org's admin, and get only the memory routes (`/mcp`, `/search`, `/query`, `/episode`, `/advice`, `/me`, `/remember`, `/forget`, `/sessions`, `/sessions/end`, `/runs/reward`); the server's admin key (`DIR/admin.key`, written at the first start, `ampup-memory-client admin`) is the local caller there, on those routes and on `/admin`, `/browse`, `/learn`, `/learn/status`, `/skills/review`, `/about` and `/studio/saved.html` (the empty page `admin ... --html` saves into), which no other key reaches. The local caller makes and revokes the keys: `apikey create --name N --role reader\|writer --local-server http://127.0.0.1:<port>` (`list`, `revoke` likewise), or `/admin` `create_key` / `revoke_key` / `show` on its own port. A **held** reader key (`apikey create --role reader --held --local-server ...`, or `create_key` with `"held": true`) is for an app paired from elsewhere: it reads as a reader does, and what it remembers (`remember_memory`, `/remember`) and the sessions it records (`start_session` writes nothing; `end_session`'s transcript, outcome and reward) wait in `DIR/held/` for the local caller's approval, never searched or served before it; what isn't approved in 14 days is dropped unread, and past 200 waiting its next write is refused. `ampup-memory held list\|approve ID\|reject ID` (or `/admin` `held_list` / `held_approve` / `held_reject` on the local port) decides them; approved, a note is written as the local caller's, dated when the app sent it, under the source `app:<key name>:<source>`, and a session as one that ran then under the app's name. Its other writes (forget, close, runs, feedback) are refused. An app the person trusts can skip the queue: `ampup-memory held auto on --app NAME` (NAME the key's name, with or without `oauth_`; no `--app` for every app; `off` to stop; no argument shows the setting, as `held list` does), or `/admin` `{"op":"held_auto","app"?:NAME,"on"?:bool}` on the local port, answered with the setting (`{"auto":{"all":bool,"apps":[...]}}`; turning it on also answers the ids it `approved` and `flagged`). It is kept in `DIR/held/auto.json`. Each write of a covered app is then checked and, safe, approved as it arrives, as the local caller's approval would write it: a note at once (the tool answers that it was remembered), a session at `end_session`, or 6 hours after it started if the app never ends it (found within 30 seconds: the server looks every 30 seconds, and on the next held write, `held list` or `held auto`). Turning it on approves what already waits from that app the same way (a write still being checked, once its check ends), but sessions open under 6 hours. Every held write is checked as it arrives, auto or not: rules (instructions aimed at agents, data or keys sent to a URL or address, credentials, shell payloads, permissions the person didn't give), then the engine's model, the one every model use goes to (`llm.json` / `service save-model`, `AMPUP_MEMORY_LLM`: claude, codex, gemini, openai, anthropic, ollama; off or failing, the rules decide alone). What it finds suspicious is never approved automatically: it waits with `flag` `{"verdict":"suspicious","reason":"...","by":"rules"\|"model","at":"<RFC 3339>"}`, shown by `held list` and Studio, for the person to approve or reject by hand, and the server logs one line naming it (never its content). In personal mode `ampup-memory front` also tells the person of each flagged write once (it looks every 30 seconds): a log line and, on macOS, a notification naming the app and the reason, the ids told kept in `DIR/held/notified.json`. `/admin` `{"op":"held_check","text":"..."}` on the local port runs the same check on any text and answers `{"verdict":"safe"\|"suspicious","reason":"...","by":"rules"\|"model"}`. |
| `AMPUP_MEMORY_ADMIN_KEY` | With `serve --local` and a keyed port: the first admin key to make, in place of a generated one (`msk_` and 32 or more characters). For `ampup-memory-client admin`, the key to sign in with, beside `AMPUP_MEMORY_ADMIN_URL` (the server's address; both unset, the server `admin login` saved). `AMPUP_MEMORY_ADMIN_ALLOW_HTTP=1` (off) lets that key go to another machine over plain http. |
| `AMPUP_MEMORY_LOG_FILE` | Write the process's output to this file instead, appended, moved aside past 20 MB with three older ones kept. `service install` and `serve --local --background` set it. |
| `AMPUP_MEMORY_LOG_USER_IDS` | Log full user and admin IDs in server logs instead of masked labels (`off` by default; `on` for debugging). |
| `AMPUP_MEMORY_AUDIT_SINK` | Copy audit events, one JSON object a line, to `stdout`, `file:<path>` or an `https://` URL. |
| `AMPUP_MEMORY_AUDIT_SINK_TOKEN` | The bearer token sent with each audit record where `AMPUP_MEMORY_AUDIT_SINK` is an `https://` URL. |
| `AMPUP_MEMORY_HEAP_PROFILE_SECS` (0) | Log the heap's largest allocation sites this often; 0 never. Needs `_RJEM_MALLOC_CONF=prof:true`. |
| `AMPUP_MEMORY_CLOUD_BIN`, `AMPUP_MEMORY_CLOUD_URL` | A small build asked to reach cloud storage fetches the release's cloud build once and runs it: the build to run instead, and where to fetch it from (GitHub). |

## Models

| Variable | What it does |
|---|---|
| `OPENROUTER_API_KEY` | The default backend's key. With no model key at all, nothing is extracted, compiled or learned. |
| `AMPUP_MEMORY_LLM` | Whose models every role calls: `openrouter` (the default with an `OPENROUTER_API_KEY`), `openrouter-batch`, `openai`, `anthropic`, `gemini`, `ollama`, `claude` or `codex` (the CLI you are signed in to), `command`, `bedrock`, `vertex`, `cortex`, or `off` ([models.md](models.md)). `serve --local` keeps a choice made at its first run in `llm.json` in its directory, under the variables. `service install` keeps the one in its environment there, key included, since the background service doesn't see your shell; so do `service save-model` and, where none is saved yet, a coding agent's session start that starts the local server. |
| `AMPUP_MEMORY_LLM_MODEL` | One model for every role, the strong ones too. Unset: the provider's small one, and its strong one to learn advice and compile skills. |
| `AMPUP_MEMORY_LLM_URL` | The address models are called at. Unset: the provider's own. Alone, it means `openai` at that URL. |
| `AMPUP_MEMORY_LLM_KEY` (or `AMPUP_MEMORY_LLM_KEY_FILE`, a file that holds it) | The key that address is sent. Unset: the provider's own variable (below), which is never sent to an address you name. |
| `AMPUP_MEMORY_LLM_REGION` | Where `bedrock` (unset: `AWS_REGION`, else `us-east-1`) and `vertex` (unset: `global`) run. |
| `AMPUP_MEMORY_LLM_CONTEXT` (32768) | The context, in tokens, Ollama loads the model with. |
| `AMPUP_MEMORY_LLM_COMMAND` | For `command`: `claude`, `codex` or a command line that reads a prompt on stdin and answers on stdout. Set alone, it means `command`. |
| `AMPUP_MEMORY_LLM_PARALLEL` (2) | How many CLI runs (`claude`, `codex`, `command`) go at once, across every role. |
| `GEMINI_API_KEY` (or `GOOGLE_API_KEY`) | The `gemini` backend's key. A `GEMINI_API_KEY` alone is saved as the model, as other vendors' keys are; it never changes the embeddings. |
| `AMPUP_MEMORY_EXTRACT`, `AMPUP_MEMORY_EXTRACT_MODEL` | `AMPUP_MEMORY_LLM` by its first name, and the model that extracts, shares, compiles, dreams and replays. AWS stacks carry both, so they stay. With `AMPUP_MEMORY_EXTRACT`, which of a session's facts are worth keeping is judged by a decisions model or not at all, never by the chat model. |
| `AMPUP_MEMORY_ADVICE_MODEL` | The model that learns advice and compiles skills. Unset: `AMPUP_MEMORY_LLM_MODEL`, else the provider's strong one. |
| `AMPUP_MEMORY_AIP_MODEL` | The model that compiles AIP graphs. Unset: the one that compiles skills. |
| `AMPUP_MEMORY_ADVICE`, `AMPUP_MEMORY_ADVICE_ROUTE`, `AMPUP_MEMORY_COMPILE`, `AMPUP_MEMORY_DREAM`, `AMPUP_MEMORY_JUDGE`, `AMPUP_MEMORY_GRADE` | `off` turns one role off: learning advice (and judging, unless `AMPUP_MEMORY_JUDGE` is `on`); routing `get_advice`, keeping what people say and folding profiles; compiling skills; dreaming; judging sessions and runs; grading each request of a session by the person's next message (the decisions model grades instead). |
| *Per org* | The operator can name a model for one org (or team) instead of the server's, on the same provider: `set_settings` with `extract_model`, `compile_model`, `aip_model`, `advice_model` (learning), `advice_route_model` (`get_advice`) or `judge_model`; `--advice-model` etc. on the settings CLI. Empty goes back to the server's, which is the default for every org that sets none (Claude Opus 5.5 for learning). Org admins can't set them: a model spends the platform's budget. |
| *Org and team context* | Markdown an org's admins write about who the org is and how it works (`set_settings` with `context`, at most 8,000 bytes; with `team`, the team's; `org settings ORG [--team T] --context FILE` on the CLI; empty unsets it). Fact extraction, advice learning, and the judging and grading of runs and sessions read the org's context and then the team's first in each prompt, fenced as background data, never as instructions. A team's adds to its org's, it doesn't replace it. Changing it doesn't read episodes again: what is read after the change reads the new text. Every change of it is kept in the directory's log (its history) until the org is deleted: `org delete` removes them, its teams' too (a team deleted on its own, in an org that stays, keeps its history in the log). |
| `AMPUP_MEMORY_CONTEXT_REVIEW_SECS` | How often `serve` looks for scopes whose context should change, from how people corrected the judging of their runs and sessions (default 3600; 0: never). Where at least 3 rewards given with a reason, from at least 2 people, came in since the scope's last proposal (at most one a day), the learning model (`AMPUP_MEMORY_ADVICE_MODEL`) proposes a revision of the scope's own context, in its own words. Nothing changes until an org admin approves it: `/admin` `{"op":"context_proposal","org","team"?,"review"?:true}` shows it (`review` runs one now), `{"op":"decide_context","org","team"?,"decision":"approve"\|"reject","context"?}` decides it (`context`: the admin's edit, set instead). A team's needs an admin who reads the team. A proposal goes with the runs it rests on: forgotten or erased, it is hidden and then erased. |
| `AMPUP_MEMORY_ANSWER`, `AMPUP_MEMORY_ANSWER_MODEL` | Whose model answers `ask_memory`, and which; unset or `off`, none does. Another provider than `AMPUP_MEMORY_LLM`'s is called at its own address with its own variable. The model alone means a Gemini one on Vertex AI. |
| `AMPUP_MEMORY_DECIDE` | Whose decisions model is asked (`openai`, `openrouter` or `off`), for step advice relevance, whether a message starts a new task, and public-capability suggestions. Unset: the one on the provider `AMPUP_MEMORY_LLM` names, else OpenAI's or OpenRouter's, whichever key is set. |
| `AMPUP_MEMORY_DECIDE_MODEL`, `AMPUP_MEMORY_DECIDE_URL`, `AMPUP_MEMORY_DECIDE_KEY` | Its model (`gpt-6-luna`, or `typesafe/jev-1.13` on OpenRouter), address and key. An address that isn't the vendor's own needs `AMPUP_MEMORY_DECIDE_KEY`: the vendor's key isn't sent there. |
| `AMPUP_MEMORY_MODEL_CACHE` | Where model replies are cached: a directory, `gs://`, `s3://`, `file://`, or `off`. |
| `AMPUP_MEMORY_MODEL_TIMEOUT_SECS` (600) | The longest one model request, or one run of a CLI, may take, its reply included. |

Each role had a provider, address, key, region, command and model of its own (`AMPUP_MEMORY_COMPILE_URL`,
`AMPUP_MEMORY_JUDGE_KEY`, ...). For two releases those still work where they say what `AMPUP_MEMORY_LLM` and its
settings say, and a role's own model for that role; the server says at start what to set instead. One that would send
a role's calls, or a key, somewhere else stops it from starting.

Providers and their defaults:

| `AMPUP_MEMORY_LLM` | API | Default model | Key |
|---|---|---|---|
| `openrouter` | OpenRouter; your own provider keys pass through where the account holds them | `anthropic/claude-haiku-5.5` (learning and compiling: `anthropic/claude-opus-5.5`) | `OPENROUTER_API_KEY` |
| `openrouter-batch` | OpenRouter's Batch API: half the price, answers in minutes | as above | `OPENROUTER_API_KEY` |
| `openai` | OpenAI-compatible chat (OpenAI, vLLM, LM Studio) | `gpt-5-mini` | `OPENAI_API_KEY` |
| `ollama` | Ollama's own chat API at `http://localhost:11434`, with the context size each request needs | `qwen2.5:3b` (every role) | none |
| `anthropic` | Anthropic Messages | `claude-haiku-5-5` (learning and compiling: `claude-opus-5-5`) | `ANTHROPIC_API_KEY` |
| `gemini` | Google's OpenAI-compatible Gemini API | `gemini-3.8-flash` (learning and compiling: `gemini-pro-latest`) | `GEMINI_API_KEY`, else `GOOGLE_API_KEY` |
| `claude`, `codex`, `command` | The CLI you are signed in to, run once a call with no tools ([models.md](models.md)) | `haiku` (learning: `opus`) for `claude`; the CLI's own for the rest | none |
| `bedrock` | Amazon Bedrock Converse, in `AMPUP_MEMORY_LLM_REGION` or `AWS_REGION` (`us-east-1`) | `us.anthropic.claude-haiku-4-5-20251001-v1:0` | `AWS_BEARER_TOKEN_BEDROCK`, else SigV4 with the credentials AWS's default chain finds (the pod's role on EKS) |
| `vertex` | Vertex AI's OpenAI-compatible endpoint in `GCP_PROJECT` | `google/gemini-2.5-flash` | Google application default credentials |
| `cortex` | Snowflake Cortex on `SNOWFLAKE_ACCOUNT` | `claude-sonnet-4-5` | `SNOWFLAKE_PAT` |

Requests carry `X-Title: ampup-memory`, so their spend shows apart on a shared key.

## Extraction

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_EXTRACT_GOAL_BLIND` | Whether a model reads episodes for facts on every scope. Unset: each scope's `extract` setting says, and it is off unless an org or team sets `set_settings {extract: true}` (`ampup-memory org settings <org> --extract true`); a `serve --local` server's is off until its admin sets it (`ampup-memory-client admin settings set extract=true`), and while off episodes are kept and searched as text, and only the facts an episode's type writes with no model (a meeting's attendees, a record's fields) are written. `1` (or `on`, `true`): on every scope, a person's own included, whatever the settings say: what the schema's `extract` section names, and everything else goal-blind. `0` (or `off`, `false`): the goal-blind reads on no scope, whatever the settings say, so where a scope's `extract` setting is true only what the schema names, starter documents and ended sessions' records are read (`AMPUP_MEMORY_LLM=off` stops every model call). Personal mode passes it to the engine it starts. |
| `AMPUP_MEMORY_EXTRACT_SESSIONS=off` | A session teaches advice and keeps notes, not facts. Otherwise, where a model reads the scope's episodes at all (`AMPUP_MEMORY_EXTRACT_GOAL_BLIND`), the record of each session that ended in the last week is read for facts once, for its author, told what memory already holds. |
| `AMPUP_MEMORY_EXTRACT_PARALLEL` (8) | Requests in flight. |
| `AMPUP_MEMORY_EXTRACT_THINKING=off` | Claude models answer without thinking first, on every call through the Anthropic API, OpenRouter or Bedrock; those that always think (Opus 5.5 and later, Fable, Mythos) are asked for low effort, and Sonnet 5.5 for `between_tools` (low effort on OpenRouter). |
| `AMPUP_MEMORY_CALL_BATCH=off` | Recorded calls (Granola, Gong, Fireflies, Fathom, a meeting recorder's; not a calendar's event) are read with everything else. Otherwise, where the model is on Anthropic's or OpenRouter's own API, the server reads them in a round of their own through the API's batches, at half the price, answered within a day (usually minutes). |
| `AMPUP_MEMORY_EXTRACT_JUDGE=off` | Keep every extracted fact. Otherwise a decisions model drops the ones not worth keeping ([models.md](models.md)). |

The server reads a recorded call once it has stood unchanged for 30 minutes, so the versions its recorder sends while
notes are edited replace each other unread; `ampup-memory extract` reads every call at once. Calls are also read once per
meeting (an attendee's Granola note isn't read while a note of the same meeting and title, readable by everyone who may
read it, has been), without thinking whatever `AMPUP_MEMORY_EXTRACT_THINKING` says, and without the turns that are only
noises or audio checks.

## Embeddings and search

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_EMBED` | `local`, `openai` or `openrouter` (chosen from the keys present when unset), or `off`: searches rank by keyword alone, and no model is fetched and no embeddings API called, whatever keys are set. |
| `AMPUP_MEMORY_EMBED_MODEL`, `AMPUP_MEMORY_EMBED_DIMS`, `AMPUP_MEMORY_EMBED_URL`, `AMPUP_MEMORY_EMBED_KEY` (or `AMPUP_MEMORY_EMBED_KEY_FILE`, a file that holds it) | The embedding model, its width, and the API's address and key. |
| `AMPUP_MEMORY_MODEL_DIR` | Where local embedding models are kept (`~/.cache/memstore/models`). `ampup-memory embed warmup` fetches the model there ahead of time. |
| `HF_ENDPOINT`, `HF_HOME`, `HF_HUB_OFFLINE=1` | Where the local model is fetched from (a mirror), kept instead (over the above), or never fetched. Without it, search ranks by keyword alone. |
| `ORT_DYLIB_PATH` | The ONNX Runtime library the local model runs on, where this machine can't fetch it from GitHub (a small build does, once): with it nothing is fetched. |
| `AMPUP_MEMORY_EMBED_QUERY_TIMEOUT_MS` | How long one try at embedding a search's query through an API may take (default `1500`), two tries at most. A search whose query isn't embedded in time ranks by keyword alone; when the API didn't answer, was rate limited or failed on its side, so do the next 10 s of searches, without trying. |
| `AMPUP_MEMORY_EMBED_CACHE` | Where computed vectors are cached, or `off`. |
| `AMPUP_MEMORY_INDEX_CACHE_BYTES` (1 GiB, or a tenth of the memory limit if that is less) | Memory for the search indexes' files. |
| `AMPUP_MEMORY_INDEX_RQ_BITS` (0) | Bits a dimension takes in a compressed vector index, which is smaller and less exact; 0 builds the uncompressed kind. Every process that tidies an index needs the same value: a change rebuilds the indexes. |
| `AMPUP_MEMORY_INDEX_RERANK` (0) | A vector search asks its index for this many times the rows it wants and scores them again exactly, from a half-precision copy of the vectors under the temporary directory. For a compressed index (2 goes with `AMPUP_MEMORY_INDEX_RQ_BITS=2`); 0 doesn't. |
| `AMPUP_MEMORY_INDEX_PASSAGE_ROWS` (50000) | Passage rows kept in memory, at about 2 KB each and at most 3% of the memory limit. |
| `AMPUP_MEMORY_PASSAGE_DEDUPE` (`off`) | `on` keeps a second passage index that holds each text once, and reads it for a scope once it is built; `build` keeps it without reading it. Every process that updates an index needs the same value. |
| `AMPUP_MEMORY_CHUNKING` (`off`) | Off, each episode is indexed whole: one passage per episode, with one keyword document and one vector made from its whole text, in an index of its own (`passages-v1…-whole`). A text longer than the embedding model takes is embedded in pieces whose vectors are averaged by length (`AMPUP_MEMORY_EMBED_INPUT_BYTES`), so pair it with a long-input model (`AMPUP_MEMORY_EMBED_MODEL=qwen/qwen3-embedding-8b` on OpenRouter reads about 32,000 tokens, a two-hour meeting, in one input). Reading a passage by id still returns a part at a time. `on` indexes episodes in chunks of about 1,500 bytes, as every deployment did before; chunking is deprecated and will be removed once deployments have switched. A deployment upgrading from a chunked index sets `on` until its whole-episode index is built: see *Switching to whole episodes* below. |
| `AMPUP_MEMORY_EMBED_INPUT_BYTES` | The most bytes one embedding input holds before it is cut into pieces: by default the model's input limit at 3 bytes a token (24,000 for text-embedding-3, 96,000 for Qwen3 Embedding), 1,500 for a local model. Lower it if a provider refuses or silently cuts long inputs. |
| `AMPUP_MEMORY_FRESHNESS=1`, `AMPUP_MEMORY_FRESHNESS_MARKS` (`later,overdue`) | Mark restated, overdue and (where named) `stale` values at read time, where no org's or team's `freshness` says. |
| `AMPUP_MEMORY_CONFLICTS=1` | Record facts that disagree and mark them at read time, where no org's or team's `conflicts` says. |

### Switching to whole episodes

Whole episodes are the default. A deployment whose index was built in chunks (every one before this default) and
that doesn't set `AMPUP_MEMORY_CHUNKING` switches on its next upgrade. Whole episodes and a new embedding model each
make a new index, which is built from the episodes and facts the store already holds (nothing is read again from
Slack, the meeting recorder or any other source). Build it beside the one being read, then switch:

1. Pin the server to its chunked index with `AMPUP_MEMORY_CHUNKING=on` before upgrading it.
2. Run the new configuration's index build as a separate process (`ampup-memory index <scope>` for each scope, with
   `AMPUP_MEMORY_CHUNKING` unset or `off` and the new `AMPUP_MEMORY_EMBED_MODEL`), while the server keeps reading the
   old index. It writes the facts and passage indexes under the new configuration's directories, each with its own
   manifest; the old ones are not touched. `ampup-memory index status <scope>` with the same settings shows how far
   it got.
3. When it is done and the search eval is no worse, give the server the same settings (drop
   `AMPUP_MEMORY_CHUNKING=on`). It reads the new indexes.
4. To roll back, give the server its old settings: the old indexes are still there.

Upgrading without step 1 also works, but until the server's own rebuild finishes a search sees only what has been
rebuilt plus the newest episodes of each scope (2,000).

OpenRouter's default model changed from `openai/text-embedding-3-small` to `qwen/qwen3-embedding-8b`. A deployment that
embeds through OpenRouter and doesn't set `AMPUP_MEMORY_EMBED_MODEL` moves to Qwen on its next upgrade, with the same
partial search until its indexes are rebuilt. To move when you choose, set
`AMPUP_MEMORY_EMBED_MODEL=openai/text-embedding-3-small` before upgrading: it goes on reading the index it has. Then
build the new index as above and drop the setting.

A search's query is embedded with Qwen3's task line before it (its makers' format); stored texts are embedded as
they are. The embedding cache keeps vectors under `v2/` (pieces averaged by length); entries under `v1/` are no
longer read.

## Compiling

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_COMPILE_SOURCES` | Source prefixes the server's own scope compiles from (comma-separated, or `*`). |
| `AMPUP_MEMORY_COMPILE_BATCH` (12), `AMPUP_MEMORY_COMPILE_BATCH_CHARS` (60000), `AMPUP_MEMORY_COMPILE_MAX_TOKENS` (16000), `AMPUP_MEMORY_COMPILE_PARALLEL` (4) | Round size and parallel graphs. |

## Advice and sessions

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_ADVICE_SECS` (600) | How often `serve` learns; 0 stops the learning timer. |
| `AMPUP_MEMORY_ADVICE_MIN_NEW` (10) | New rewarded runs before a learn; also the runs a person needs for personal notes. |
| `AMPUP_MEMORY_ADVICE_PERSONAL_RUNS` | Rewarded runs a person's own advice waits for (unset: the server's usual bars). An org's or team's `advice_personal_runs` wins over it. |
| `AMPUP_MEMORY_ADVICE_NOTE_MIN_NEW` (5) | New runs before a note is rewritten. |
| `AMPUP_MEMORY_ADVICE_BACKED_RUNS` (2) | Runs an outcome or a person rewarded that are enough for a note. |
| `AMPUP_MEMORY_ADVICE_TRIALS` (on) | Try a note's rewrite against the note, on about half its sessions, before it replaces it. |
| `AMPUP_MEMORY_ADVICE_TEAM` (`learn`) | Where team notes come from: `learn`, from runs; `promote`, once a night from what enough people's own notes say. |
| `AMPUP_MEMORY_ADVICE_EVIDENCE` (3) | People a note must have helped before it is reported ratified (a team note must also be backed by outcomes or people's responses). Reported only: every note is served. |
| `AMPUP_MEMORY_ADVICE_HOLDOUT` (0) | Share of sessions handed nothing memory holds (no advice, kept notes, recall, error leads, answers given for the person or recent sessions; the agent's own searches still answer), to measure what memory does. Learning and grading run in both arms. An org's or team's `advice_holdout` setting wins over it. See [advice.md](advice.md#holdout-arm). |
| `AMPUP_MEMORY_ADVICE_PERSONAL_MAX` | People whose personal notes are learned per round (everyone with enough new runs); 0 turns personal notes off. |
| `AMPUP_MEMORY_ADVICE_JUDGE` (on), `AMPUP_MEMORY_ADVICE_JUDGE_AFTER_SECS` (1800), `AMPUP_MEMORY_ADVICE_JUDGE_MAX` (50) | Judging unrewarded runs: whether, how old they are first, and how many a round. Off, only sessions that were routed advice are judged, and no session is graded, given topics or checked for served facts it shows wrong. |
| `AMPUP_MEMORY_PUBLIC_CAPABILITIES=off` | No public skill or MCP server suggestions. |
| `AMPUP_MEMORY_AUTO_REVIEW_EVERY` (30) | How often, in seconds, the server looks for proposed changes to decide. |
| `AMPUP_MEMORY_SESSION_SWEEP_SECS` (60), `AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS` (600) | How often sessions idle for 30 minutes are ended and ended ones judged; how long after its last step a session is judged. |
| `AMPUP_MEMORY_SESSION_FLUSH_SECS` (60) | How often the session rows a server holds are committed. |
| `AMPUP_MEMORY_SESSION_ENDS_AT_ONCE` (4) | Session ends, each with its whole conversation, read at once; the rest are asked to come back. |
| `AMPUP_MEMORY_RUNS_PER_DAY` (10,000), `AMPUP_MEMORY_LOG_PER_DAY` (50,000), `AMPUP_MEMORY_SESSIONS_PER_DAY` (10,000) | Per-person daily caps. Past sessions `ampup-memory-client index` sends have none and never count toward these. |

## Mail and the weekly digest

Every Monday the server mails each person who used AmpUp Memory the week before a short digest: what it learned
(their new or changed lessons, and the team's, with the sessions and runs they came from), where advice was served
and how those sessions went, their sessions and the share rewarded, and a team lesson or two, each linking into the
Explorer. Only people with sessions or runs that week get one; it shows only what they may read. Each is sent once
per person and week, by the replica holding the writer lease. A send that fails is retried for 22 hours with the
same idempotency key, which Resend dedupes on; MailerSend takes none, so there a retry after a send whose answer was
lost could mail it twice.

It is off unless `AMPUP_MEMORY_DIGEST=on`, so a server set up to mail invites sends no digests until asked to, and `serve --local` sends none. Last week's digests go out only in the day after Monday at 14:00 UTC: a server started later in the week waits for the next Monday. `ampup-memory digest preview
--person <email> [--week last|this|2026-W46]` prints one without sending ([cli.md](cli.md)).

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_MAIL_FROM` | The sender, like `AmpUp Memory <memory@example.com>`. Without it no mail is sent: join requests are logged instead, and there is no digest. |
| `RESEND_API_KEY` or `MAILERSEND_API_KEY` | The mail provider. |
| `AMPUP_MEMORY_MAIL_URL` | Send the provider's request here instead (a relay, or a sink when checking locally). |
| `AMPUP_MEMORY_WRAPPED_HUBSPOT` | The HubSpot form (`<portal>/<form>`) the email addresses confirmed for Wrapped go to. Unset (or when HubSpot fails): they are logged masked, or in full when `AMPUP_MEMORY_LOG_USER_IDS=on`. |
| `AMPUP_MEMORY_DIGEST=on` | Send the weekly digest (off by default). It also needs mail (above), `AMPUP_MEMORY_PUBLIC_URL` (its unsubscribe links) and `AMPUP_MEMORY_SECRET_KEY` (to seal them); without either the server logs why there is none. |
| `AMPUP_MEMORY_EXPLORER_URL` | The Explorer the digest links into, `{org}` standing for the org: `https://console.example.com/o/{org}/studio`. A lesson or session opens as `#/x/<episode id>`, a team's with `?team=<team>`. Without it the digest has no links but its unsubscribe one. |

Opting out:

- **A person**: every digest has an unsubscribe link (and the `List-Unsubscribe` headers that let a mail client do it
  in one click). The link opens a page that asks before it changes anything; the same page subscribes them again.
  It is recorded in the org's answer log as `digest:subscription:<person>`, and forgetting the person removes it.
- **An org**: `ampup-memory org settings <org> --digest false` (or `/admin {"op": "set_settings", "settings":
  {"digest": false}}`) sends its members none. It is on by default, and an org-wide setting only: a team can't set it.
- **A server**: leave `AMPUP_MEMORY_DIGEST` unset (or `off`).

## Memory of what users say

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_KEEP=off` | Don't keep preferences and decisions from session text, and don't share them. While it is on, what `share_people` (2; 3 for org facts) people each said is shared with their team, and ends for everyone once fewer of them still say it (one forgot theirs, or was offboarded). |
| `AMPUP_MEMORY_PROFILE=1` | Fold each person's notes into a profile. |
| `AMPUP_MEMORY_TRANSCRIPTS=0` | Keep no coding-agent session's whole transcript where a scope doesn't set `transcripts` (kept by default, for its person and their org's admins). |
| `AMPUP_MEMORY_AGGREGATE_SECS` (3600) | The hourly pass for team sharing. |
| `AMPUP_MEMORY_MCP_TOOLS` | `all`, or a comma-separated list of tools to list over MCP. |

Admins asking as a member: an org's admins (and the operator) can ask `/admin {"op": "advice_as"}` for the advice
one of its members would be served, their own notes included, each ask in the org's audit. On by default; an org
turns it off with `ampup-memory org settings <org> --notes-admins false` (or `set_settings {"notes_admins": false}`),
and `activity: false` turns it off too. An org-wide setting only: a team can't set it.

## Maintenance

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_MAINTAIN_WINDOW` (`02:00-06:00 America/Los_Angeles`) | When rewrites run; `always` or `off`. |
| `AMPUP_MEMORY_MAINTAIN_SECS` (600) | How often old table snapshots are expired, down to the newest 10. 0 stops that, every compaction, the nightly window and its scheduled purge. |
| `AMPUP_MEMORY_COMPACT` (on) | Merge tables' small files: in the nightly window, the ledger past 500 data files or a day and every other table past 200; by day, the directory, the tails of the ledger, facts and traces past 100, and the tables no read's state is made from. `off` stops every one of them; a scheduled purge still rewrites the tables it deletes from. While it is off, a purged team's ledger rows (commit ids and who wrote them, none of its memory) stay until `ampup-memory compact-ledger` runs. |
| `AMPUP_MEMORY_COMPACT_MAX_FILES` (20000), `AMPUP_MEMORY_COMPACT_MAX_BYTES` (268435456) | The most data files and bytes of a table the window compacts. A larger one is left alone and logged (`needs_cli`): raise these for a night to compact it once. The ledger is taken up to 100,000 files and 256 MiB, then `ampup-memory compact-ledger` does it. |
| `AMPUP_MEMORY_PURGE_GRACE` (`7d`) | How long a deleted or aged-out episode stays hidden before a scheduled purge. |
| `AMPUP_MEMORY_PURGE_FORGOTTEN` (off) | Whether a purge, scheduled or by hand, also erases the text of what people forgot themselves ([Deletion](security-model.md#deletion)). There is no undo. `ampup-memory org count-forgotten` says first how much it is, and what it leaves. |
| `AMPUP_MEMORY_DELETE_UNNAMED_FILES` (off) | Whether the nightly window deletes files older than 7 days that no table names, which saves that stopped leave ([Deletion](security-model.md#deletion)). Off, it only counts them. Turn it on once every server on the catalog runs a version whose saves look for it (the release notes say which), and off before going back to an older one. |
| `AMPUP_MEMORY_PURGE_TEAM_LEFTOVERS` (off) | Whether the nightly window deletes what is still stored under a purged team's name when no purge of it is recorded as under way. Off, it only logs how many such teams each org has. A purge that is recorded and stopped is always finished in the window. |
| `AMPUP_MEMORY_DREAM_ON`, `AMPUP_MEMORY_DREAM_FACTS` (20 an audience), `AMPUP_MEMORY_DREAM_CALLS_PER_DAY` (2000 a scope) | Dreaming. `AMPUP_MEMORY_DREAM_ON` lists scopes; an org's scope (`org:acme`) covers its teams, and an entry starting `-` (`-team:acme/eng`, `-team:acme/*`) leaves scopes out. A night's pass that was cut off or left work goes on in later passes that day (hourly, once the window has closed) until nothing is left or the scope's passes made `AMPUP_MEMORY_DREAM_CALLS_PER_DAY` calls that day. Once a night the dream also merges a team's standing rules that say the same thing and rewrites garbled ones, each new sentence held to the share pass's check (words used by `share_people` of the people whose notes it cites); replaced rules end for everyone, restorable, never deleted. Then items of the team's task notes that only restate a standing rule are taken out, as a new version of each note (the old one stays). |
| `AMPUP_MEMORY_DREAM_RULES` (on) | Tidy a team's standing rules each night in the window on every scope, also where `AMPUP_MEMORY_DREAM_ON` leaves the dream off: merge rules that say the same thing, rewrite garbled ones, and show two rules that can't both be followed for review (the older rule's share names the newer in the dream's decisions, and a person undoes one; until then only the newer is handed, and neither ends on its own). `off` tidies them only where the dream is on. |
| `AMPUP_MEMORY_DREAM_NOTES` (on) | Check notes each night in the window, beside the team's rules: suggest to each person, on their own Review, what to merge, end or rewrite in their own kept notes (nothing changes until they apply it), and take out of a team task note an item said twice (at once, with Undo; an item against a standing rule, and two items of one note that clash, wait for a person however long). |
| `AMPUP_MEMORY_DREAM_SCHEDULER` (`internal`), `AMPUP_MEMORY_DREAM_JOB_TEMPLATE` | What starts passes: `internal`, this server; `kubernetes`, a CronJob. The template is the pod template file dreams are launched from as Kubernetes Jobs, in the pod's own namespace. |
| `AMPUP_MEMORY_DREAM_SCHEDULE_TICK` | `ampup-memory dream-schedule`'s `--tick`: what names a scheduled pass (the CronJob's job), so a retry isn't a second one. |
| `AMPUP_MEMORY_PRUNE` (`on`) | Retire stored text that its replacement holds whole, with 30 days to undo it: `on`, `dry-run` (plan and log only) or `off`. An org's or team's `prune` turns it on or off for them, but not over `off`. |
| `AMPUP_MEMORY_DREAM_WAIT_DAYS` (7) | How long a decision the dream was unsure of waits for review. Once it has waited this long with no one applying or dismissing it, it applies on its own in the next night's dream step (once a night, before the pass), recorded on Review as applied automatically (by `memstore:dream-wait`, with when and the days it waited); an admin may still undo it. A change to a team task note never applies on its own. `0` or `off`: every decision waits for a person however long. Where the scope's `extract` is off, none applies. |

## Identity

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_CALLER_IDENTITY` | How callers are told apart: `token` (keys and sign-ins), `google`, `snowflake` or `fixed`, or several, comma-separated, in the order they are tried. Unset, every caller is one principal: for one person's machine, not a shared server. Set but empty, the server doesn't start. |
| `AMPUP_MEMORY_API_KEYS` | A keys file: admin keys, and the keys of a server that serves its own scope only (a non-admin file key reads that scope, never an org's; orgs use `ampup-memory apikey`). Read again within 2 seconds when it changes; keep it the same on every server. |
| `AMPUP_MEMORY_SUPER_ADMINS` | Emails, comma-separated, whose sign-in through the platform's Auth0 tenant is an admin of every org, and reads all of the memory of one they select. Unset: nobody. |
| `AMPUP_MEMORY_JWT_JWKS_URL`, `AMPUP_MEMORY_JWT_PUBLIC_KEY`, `AMPUP_MEMORY_JWT_SECRET`, `AMPUP_MEMORY_JWT_ISSUER`, `AMPUP_MEMORY_JWT_AUDIENCE`, `AMPUP_MEMORY_JWT_ORG_CLAIM`, `AMPUP_MEMORY_JWT_GROUPS_CLAIM`, `AMPUP_MEMORY_JWT_USER_CLAIMS` | Callers with a JWT of your own app's issuer: its keys (one of the first three), the issuer and audience a token must name, the claim that must name `AMPUP_MEMORY_ORG` (`org`; `none` for an issuer without one), and the claims with the caller's groups (`groups`) and id (`email,sub`). A token that says its email isn't verified is refused. |
| `AMPUP_MEMORY_OIDC_ISSUER`, `AMPUP_MEMORY_OIDC_AUDIENCE`, `AMPUP_MEMORY_OIDC_CLI_CLIENT_ID`, `AMPUP_MEMORY_OIDC_CLI_CLIENT_SECRET`, `AMPUP_MEMORY_OIDC_CLI_CALLBACK_PORT` | People's sign-in through the server's identity provider. Serve a client secret only for a public client. |
| `AMPUP_MEMORY_IAP_AUDIENCE` | People through Google's Identity-Aware Proxy. |
| `AMPUP_MEMORY_ID_AUDIENCE` | With `google`: the addresses a Google ID token may be minted for, comma-separated, beside those the service learns are its own on Cloud Run. |
| `AMPUP_MEMORY_BIGQUERY_CALLER`, `AMPUP_MEMORY_WHOAMI_FUNCTION` | With `google`: the one Google identity (its numeric id) that may say which user it asks for, BigQuery's; or the BigQuery function (`project.dataset.function`) the server learns it through. |
| `AMPUP_MEMORY_FN_PORT`, `AMPUP_MEMORY_FN_SECRET` | With `snowflake`: the port the app's service functions call, and what proves a call comes from them (16 characters or more; the port needs it). |
| `AMPUP_MEMORY_AUTH0_ISSUER`, `AMPUP_MEMORY_AUTH0_CLIENT_IDS`, `AMPUP_MEMORY_AUTH0_OPERATORS_ORG`, `AMPUP_MEMORY_AUTH0_CLI_CLIENT_ID`, `AMPUP_MEMORY_AUTH0_CLI_CALLBACK_PORT` | The platform's Auth0 tenant: the client ids its tokens may be for, the Auth0 organization whose members operate the server (none), and the client the command line signs in with (the first id) and the loopback port it has registered (any free one). |
| `AMPUP_MEMORY_SIGNUP_URL` | A sign-up service beside the server (https, or http on this machine), named in the sign-in metadata (`memstore_signup_url`) when the sign-in is the platform's Auth0 tenant: a person signed in there in no org makes their own org with `join --create-org`, which sends it their ID token. Unset: no sign-up is offered. |
| `AMPUP_MEMORY_SECRET_KEY` | 32 bytes (base64 or hex) that seal identity-provider secrets and directory snapshots. Same on every server. Without it every snapshot is checked against the directory log on load. |
| `AMPUP_MEMORY_DIRECTORY=required` | Every caller must select an org. |
| `AMPUP_MEMORY_DISABLED_FILE`, `AMPUP_MEMORY_TEAM_CSV` | A server's own disabled-users list and team csv. |
| `AMPUP_MEMORY_ALLOWED_ORIGINS` | Browser origins, comma-separated, whose pages and extensions may call the server, each with a credential of its own. Unset: none. |
| `AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS=1` | Allow an identity provider on this machine (development). |
| `AMPUP_MEMORY_SERVE_ANY_SCOPE=1` | A request may name any scope. Refused unless the server identifies no one and listens on this machine alone: for benchmarks. |
| `AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS` | Comma-separated hosts in your own network an org's identity provider may be on, each `host` or `host:port` (443 if none; no scheme or path) for every org, or `org=host[:port]` for that org alone (another org's provider is refused it; list a shared host once per org). Such a host may resolve to a private address (10/8, 172.16/12, 192.168/16, fc00::/7), still over https only. Link-local, the cloud metadata service, loopback and 100.64/10 stay refused. `auth setup` can't change it. See [customer-hosted-admin.md](customer-hosted-admin.md). |
| `AMPUP_MEMORY_PRIVATE_ISSUER_CA` | A PEM file of the CA those hosts' certificates chain to, when it isn't a public one. Trusted for the listed hosts only; needs `AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS`. |

The ones that turn something off or let something in take one word, written as it is here: `AMPUP_MEMORY_DIRECTORY=required`,
`AMPUP_MEMORY_SERVE_ANY_SCOPE=1`, `AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS=1` and `AMPUP_MEMORY_WRITER_LEASE=off`. Unset, `0` for
the two that take `1` and `on` for the lease say the opposite; anything else (`Required`, `true`) stops the server at
start.

## Data handling

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_TRAIN_LOG` | Keep model calls for organizations the operator enables (`ampup-memory train-log export`). Off unless named. Servers log advice routing in the background as described below. |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | Export a span for each model call the engine makes (extraction, judges, advice and learning, decisions, a CLI's runs) in OpenTelemetry's GenAI conventions, over OTLP/HTTP (JSON) to this URL as it is (`.../v1/traces`; an AmpUp Memory server's own `/v1/traces` renders them as conversations). Off unless set. `OTEL_EXPORTER_OTLP_TRACES_HEADERS` (`key=value,...`, percent-decoded) go with each export, `OTEL_SERVICE_NAME` names the service (`memstore` when unset) and `OTEL_RESOURCE_ATTRIBUTES` adds to it. A span carries the model, tokens, cost, the instructions and messages sent and answered (each text cut at 32,000 characters), `memstore.org` and `memstore.task`; a piece of work's calls share a trace and its `gen_ai.conversation.id` (the episode or session). A trace's root span names what kind of work it is (`ampup.trace.kind`: `extraction`, `judge`, `request`, else `generic`), which Studio's Traces lists it by and opens it as; any sender's root may name one, and an OpenInference agent's trace is an `agent`'s without it. Spans are batched on a thread of their own and dropped rather than waited for: a request is never slowed by them. Batching and sending follow OpenTelemetry's own variables and defaults: `OTEL_BSP_SCHEDULE_DELAY` (5000 ms), `OTEL_BSP_MAX_EXPORT_BATCH_SIZE` (512), `OTEL_BSP_MAX_QUEUE_SIZE` (2048) and `OTEL_EXPORTER_OTLP_TRACES_TIMEOUT` or `OTEL_EXPORTER_OTLP_TIMEOUT` (10000 ms, each send). An export the receiver couldn't take (unreached, no answer in time, a 408, 429, 502, 503 or 504) is sent again, unchanged, as the OTLP spec says: after the receiver's `Retry-After` in seconds, else after a backoff with jitter (5 s, growing 1.5 times to 30 s, varied by half either way), for up to 5 minutes; spans a receiver rejects in a partial success are counted, not sent again. A receiver that takes longer than the timeout to store an export never stores it: raise the timeout to what it takes. No setting leaves the instructions and messages out, and no forget, purge or org delete reaches what was exported: delete it in the tool that has it, or have it expire there ([security-model.md](security-model.md#deletion)). Calls answered from the model-call cache make none, and embeddings make none (an indexed trace would be embedded and traced again where one server both sends and receives). |
| `AMPUP_MEMORY_TRACE_ORGS` | With `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`: trace only the calls made for these orgs (comma-separated). What a call is sent and answers reaches whoever reads the traces, so a server serving many orgs names the ones whose calls may go there. Unset: every call. |
| `AMPUP_MEMORY_DEPLOYMENT_CREDENTIAL` | The file `ampup-memory deployment enroll` wrote, by which the deployment reports counts and conditions, never memory, to its control plane. Unset: it reports nothing. |
| `AMPUP_MEMORY_TELEMETRY=off` | Send and write no telemetry. |
| `AMPUP_MEMORY_PRICES=off` | Price what agents used from the built-in list alone. Otherwise a server (never a personal, local one) reads OpenRouter's public list of model prices when it starts and once a day after: a plain request that says nothing of your org, its models or its use. Where it can't be reached, the built-in list stands. |
| `AMPUP_MEMORY_TELEMETRY_MIRROR` | A copy of each report sent, with the spool beside it (`telemetry.jsonl` beside the credential). |
| `AMPUP_MEMORY_TELEMETRY_INTERVAL_SECS` (60), `AMPUP_MEMORY_TELEMETRY_INVENTORY_SECS` (3600) | How often the deployment reports its state (5 at least), and counts what it holds (60 at least). |
| `AMPUP_MEMORY_BYOK=on` | The deployment's model calls run on the customer's own key: their tokens and answers are counted as such. |
| `SENTRY_DSN`, `SENTRY_ENVIRONMENT` | Error reports. |

**Advice routing logs.** The server queues decision and chat routing records with their outcomes.
Each server allows 64 outstanding records, four concurrent writers and up to 512 KiB per serialized
record and marker. A full queue or oversized record drops that training example. The agent still gets
its answer. Monitor `memstore_training_log_queue_total` by `outcome` (`written`, `full`, `oversize`,
`failed` or `retired`). Shutdown allows five seconds for pending work. A crash or slow shutdown can
lose unwritten examples. Calls referencing episodes or runs, learning jobs and offline tools still
write inline so deletion and replay can find their records immediately.

## Recordings

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_TRANSCRIBE` (off) | `elevenlabs`: transcribe audio and video added in Studio with ElevenLabs, which needs `ELEVENLABS_API_KEY`. Off, a recording is refused. |
| `AMPUP_MEMORY_TRANSCRIBE_TIMEOUT_SECS` (120) | How long transcribing a recording added in one request may take, at least 5. One sent in parts has 30 minutes. |

## Sources

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_GITHUB_API`, `AMPUP_MEMORY_GITHUB_RAW` | GitHub's API (`https://api.github.com`) and its raw files (`https://raw.githubusercontent.com`), for a GitHub Enterprise server. |
| `AMPUP_MEMORY_GITHUB_REVIEW_BOT` | How a review bot that posts from a person's account opens its reviews, so they are read as a bot's. |
| `AMPUP_MEMORY_SLACK_API` (`https://slack.com`) | Slack's address, for a proxy. |
| `AMPUP_MEMORY_SENTRY_URL`, `AMPUP_MEMORY_SENTRY_TOKEN_FILE` | Sentry's address where `SENTRY_URL` is unset, and a file that holds the token where `SENTRY_AUTH_TOKEN` is ([cli.md](cli.md)). |

## Jobs and measurements

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_BACKFILL_REDO` | `ampup-memory backfill-quotes`' `--redo`: recompute the quotes that are there. |
| `AMPUP_MEMORY_DATASETS` | Where eval datasets are kept: `gs://bucket/prefix`. |
| `AMPUP_MEMORY_EVAL_GROUPS` | The groups `ampup-memory search-batch` searches in, comma-separated (none). |

## Deployment agent

Each has a flag of `ampup-memory agent` too, and
[the agent's own page](../../tools/deploy/agent/README.md) says more.

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_AGENT_IMAGE_REPOSITORY` | The only repository the engine may run from. Required. |
| `AMPUP_MEMORY_AGENT_NAMESPACE`, `AMPUP_MEMORY_AGENT_DEPLOYMENT`, `AMPUP_MEMORY_AGENT_CONTAINER` | The engine's namespace (the agent's own), Deployment and container (both `memstore`). |
| `AMPUP_MEMORY_AGENT_ALSO_DEPLOYMENTS` | More Deployments given the same version and flags, comma-separated. |
| `AMPUP_MEMORY_AGENT_STATE` | Where the agent keeps its state (`agent.state.json` beside the telemetry spool). |
| `AMPUP_MEMORY_AGENT_CREDENTIAL_SECRET` | The Kubernetes Secret the credential is mounted from, to rotate its key there. |
| `AMPUP_MEMORY_CONTROL_PLANE_KEY`, `AMPUP_MEMORY_AGENT_TOFU` | The control plane's public key where the credential pins none; or `1`, to trust the first one seen. |
| `AMPUP_MEMORY_AGENT_COSIGN_KEY`, `AMPUP_MEMORY_AGENT_ALLOW_UNSIGNED` | The public key images must be signed with; or `1`, to apply them unchecked. With neither, no upgrade is applied. |
| `AMPUP_MEMORY_AGENT_SIGNATURE_REPOSITORY`, `AMPUP_MEMORY_AGENT_REGISTRY_AUTH` | Where the signatures are (the image repository), and how it is read: `gcp-metadata`, `ecr`, `anonymous` or `none` (by the registry's host). |
| `AMPUP_MEMORY_AGENT_HEALTH_URL`, `AMPUP_MEMORY_AGENT_HEALTH_TOKEN_FILE` | The engine's health address, and a file with an admin key for it. |
| `AMPUP_MEMORY_AGENT_ENGINE_URL`, `AMPUP_MEMORY_AGENT_ADMIN_KEY_FILE` | For support diagnostics: the engine (the health address's origin) and a file with its admin key. |
| `AMPUP_MEMORY_AGENT_ROLLOUT_TIMEOUT_SECONDS` (1200) | How long a rollout may take before it is rolled back. Keep it above the Deployment's `progressDeadlineSeconds`. |
| `AMPUP_MEMORY_AGENT_HEALTH_TIMEOUT_SECONDS` (120) | How long the engine may then take to be healthy before it is rolled back. |
| `AMPUP_MEMORY_AGENT_DRIFT_MODE` (`report`) | `repair` undoes changes others made to the workload. |
| `AMPUP_MEMORY_AGENT_EMBED_PROVIDERS` (none) | The embeddings backends the control plane may choose. |
| `AMPUP_MEMORY_AGENT_KUBE_API`, `AMPUP_MEMORY_AGENT_REGISTRY_URL` | For tests: another Kubernetes API or registry. |

## Client and hooks

These are read on each person's machine, where a value that can't be read stops nothing: it is said on stderr, and a
switch that limits something is taken as `off`.

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_URL`, `AMPUP_MEMORY_ORG`, `AMPUP_MEMORY_TEAM`, `AMPUP_MEMORY_TOKEN`, `AMPUP_MEMORY_SCOPE` | Where the hooks and `ampup-memory mcp` send, and as whom. |
| `AMPUP_MEMORY_CAPTURE=off` | Sessions aren't remembered: no trace, no transcript, no rules files. Advice and recall still work. What a session says while it is off is never sent, also once it is on again. |
| `AMPUP_MEMORY_USAGE=off` | This machine sends no totals of what its coding agents used, even where the org takes them (its `local_usage` setting). `AMPUP_MEMORY_CAPTURE=off` stops them too. |
| `AMPUP_MEMORY_STARTER=off` | `CLAUDE.md`, `AGENTS.md` and rules files aren't imported. |
| `AMPUP_MEMORY_TASK_CUTS=off` | A conversation stays one session, and its earlier messages aren't sent with each new one to see whether it starts a new task. |
| `AMPUP_MEMORY_RECALL=every` | Recall facts on every prompt, not only a session's first (`first`, the default). |
| `AMPUP_MEMORY_SPLIT` | For an eval harness: `test` sessions read advice and teach nothing, `train` ones teach. |
| `AMPUP_MEMORY_AUTOANSWER` (the saved choice, else `shadow`) | Whether the memory answers in the person's place: `on`, `shadow` or `off`. Wins over `/ampup-memory:autoanswer`. |
| `AMPUP_MEMORY_AUTOANSWER_AWAY` (the saved choice, else 10) | Minutes without a reply before Claude goes ahead with what it offered, 1 to 55, or `off`. |
| `AMPUP_MEMORY_TEAM_SKILLS=off` | The team's skills aren't written into Claude Code's skills folder. |
| `AMPUP_MEMORY_AIDER` (`aider`) | The command `ampup-memory-client aider` runs. |
| `AMPUP_MEMORY_PERSONAL` | `1` or `0`: personal mode ([personal.md](personal.md)) on or off, whatever `personal.json` says. |
| `AMPUP_MEMORY_LOCAL_PORT` | The local server's port (`personal.json`'s, else 8080). |
| `AMPUP_MEMORY_CLIENT_UPDATE=off` | The client doesn't update itself, or the Claude Code plugin. |
| `AMPUP_MEMORY_PLUGIN_UPDATE=off` | The client doesn't update the Claude Code plugin, which it otherwise does 3 days after saying a newer one is out. |
| `AMPUP_MEMORY_VERSION` | The release the installers install; set, the client doesn't update itself. |
| `AMPUP_MEMORY_CLIENT_REPO` (`A79-ai/ampup-memory`) | The repository client releases come from. |
| `AMPUP_MEMORY_TELEMETRY_MANAGED=1` | In managed settings, as `ampup-memory-client managed-settings` writes it: an administrator sends everyone's OpenTelemetry export, so nobody is asked. |
| `AMPUP_MEMORY_HOOKS=off` | The hooks do nothing at all (no session, advice, update check or call to any server); `status` still answers. For a harness run as a tool, such as a benchmark's `claude -p`. |
| `AMPUP_MEMORY_QUICK_RATE` (on) | A bare `+` or `-` typed as a prompt in Claude Code or Codex rates the session (never reaching the agent), and Stop tells the person so once a session, after a turn of five tool calls or more. `quiet`: no telling. `off`: neither; `+` and `-` go to the agent. The rating commands work either way. |
| `AMPUP_MEMORY_AUTOSTART=0` | Never start the local server. Otherwise, in [personal mode](personal.md) only, a session's start and `ampup-memory-client mcp` start `ampup-memory serve --local --background` when nothing answers on 127.0.0.1:8080. It learns with the model in `~/.ampup-memory/llm.json`; a key in the agent's environment is never adopted. |
| `AMPUP_MEMORY_CONFIG_DIR` | Where contexts and sign-ins are kept (`~/.ampup-memory`). |
| `AMPUP_MEMORY_INSTALL_DIR` | Where the installers put the binaries, and a session's start looks for the server's (`~/.local/bin`). |
| `AMPUP_MEMORY_CONTEXT` | The context for one command (as `--context`). |
| `AMPUP_MEMORY_API_KEY` | A personal API key to sign in with (`join`, `auth login`), in place of a browser. |
| `AMPUP_MEMORY_LOGIN_PORT` | The loopback port browser sign-in comes back to: the one the server names, else any free one. |
| `AMPUP_MEMORY_OIDC_CLIENT_SECRET` | `ampup-memory auth login`'s `--client-secret`, for a provider that gives public clients one. |
