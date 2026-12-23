# Configuration

Everything is configured from the environment. Defaults are in parentheses. Per-org and per-team settings, set
with `ampup-memory org settings <org> [--team <team>] --<setting> <value>` or `/admin {"op": "set_settings"}`, win
over the server's variables where both exist; a team's setting wins over its org's.

A blank value is an unset one. A value that can't be read (`AMPUP_MEMORY_EXTRACT_PARALLEL=lots`) stops the server at
start, with the variable's name and what it takes; a few variables not checked this way yet still fall back to their
default. A variable that is no longer a setting is named once at start, and in `ampup-memory doctor`, with what holds
now; one that kept something from happening stops the server instead, saying what to set.

## Server

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_PLATFORM` | The catalog: `local`, `rest`, `gcp`, `aws`, `snowflake`, `databricks` ([self-hosting.md](self-hosting.md)). Not needed with `serve --local`. |
| `AMPUP_MEMORY_WAREHOUSE`, `AMPUP_MEMORY_REST_URI`, `AMPUP_MEMORY_REST_PROPS` | The `rest` (and `local`) catalog. |
| `AMPUP_MEMORY_INDEX_URI` | Where search indexes live: a path, `gs://…`, `s3://…` (`~/.cache/memstore/index`). |
| `AMPUP_MEMORY_SERVE_BIND` | The address to listen on (127.0.0.1). `serve --local` refuses anything else. |
| `AMPUP_MEMORY_PUBLIC_URL` | The server's public URL (like `https://memory.example.com`), named in sign-in discovery and every 401's `WWW-Authenticate`; never taken from a request's `Host`. With `token` identity a server that listens beyond loopback refuses to start without it. |
| `AMPUP_MEMORY_CALLER_IDENTITY` | How callers are identified: unset, `token`, `google`, `snowflake`, or a list ([security-model.md](security-model.md)). |
| `AMPUP_MEMORY_METRICS_PORT` | Serve `/metrics` on its own port. |
| `AMPUP_MEMORY_MAX_STALENESS_MS` (1000), `AMPUP_MEMORY_HARD_STALENESS_MS` (60000) | How stale a cached read may be before a background refresh, and before a read blocks. |
| `AMPUP_MEMORY_CATALOG_REFRESH_SECS` (300) | How often the catalog connection is rebuilt for fresh tokens. |
| `AMPUP_MEMORY_STORAGE_REQUESTS` (64) | Object-store requests in flight per process. |
| `AMPUP_MEMORY_MEMORY_BYTES` | The memory the process may use, in bytes, which its caches are sized by (its container's limit, else none). |
| `AMPUP_MEMORY_KEEP_WARM_SECS` (20) | How often scopes read lately are kept warm; 0 never. |
| `AMPUP_MEMORY_MAX_BLOCKING_THREADS` (Tokio default, 512) | Optional positive limit on blocking threads for `serve`, in addition to async workers. Excess work queues. Very low limits can stall file I/O. The memory log reports total serving runtime threads, their peak, and how long its sample waited to start. |
| `AMPUP_MEMORY_READY_TIMEOUT_SECS` (300) | Log a warning if startup takes this long. The server stays unready until required reads succeed. This also bounds how long a standalone loopback request can wait for startup. |
| `AMPUP_MEMORY_STUDIO_PRELOAD` (on) | Preload Studio in the background after readiness. Set to `off` to skip the entire startup job, including reader priming. Studio then loads data on demand. Serving readiness checks are unchanged. |
| `AMPUP_MEMORY_STUDIO_PRELOAD_DELAY_SECS` (90) | On a dedicated cell, wait this many seconds after readiness before starting Studio preload. Set to `0` to start immediately. Studio requests still load data on demand. Ignored on the default cell, in standalone mode and when preload is off. |
| `AMPUP_MEMORY_PRIME_AT_ONCE` (1), `AMPUP_MEMORY_PRIME_SECS` (60) | Number of Studio readers per background batch (0 disables reader priming) and the shared time budget to start priming additional scopes. The served scope and the cell's own org and teams are exempt from the time budget. |
| `AMPUP_MEMORY_BACKGROUND_YIELD_MS` (1500) | How long background jobs pause at each checkpoint for active requests, including MCP calls. An operation already running can finish. Set to 0 to disable pauses. |
| `AMPUP_MEMORY_BACKGROUND_HEAVY` (1), `AMPUP_MEMORY_BACKGROUND_LOADS` (4) | Limits on concurrent heavy background jobs and background table loads, shared with Studio. Each limit accepts 0 for unlimited. |
| `AMPUP_MEMORY_BACKGROUND_CATALOG_READS_PER_MIN` (0) | Catalog loads background work may make a minute, to share a catalog's quota among servers; 0 for no limit. |
| `AMPUP_MEMORY_WRITER_LEASE` | `off` skips the writer lease (one server per catalog only). |
| `AMPUP_MEMORY_SHUTDOWN_DRAIN_SECS` (5), `AMPUP_MEMORY_SHUTDOWN_WAIT_SECS` (60) | Drain and wait on SIGTERM. |
| `AMPUP_MEMORY_SLOW_REQUEST_MS` (1000) | Log requests at least this slow. |
| `AMPUP_MEMORY_MAX_EPISODES` | Cap the episodes a deployment holds. |
| `AMPUP_MEMORY_RATE_LIMIT`, `AMPUP_MEMORY_INGEST_RATE_LIMIT` | Per-caller token buckets, e.g. `60/min:120`; `off` for none. A batch costs a token per item. |
| `AMPUP_MEMORY_MAX_CONNECTIONS` (4096), `AMPUP_MEMORY_MAX_IN_FLIGHT` (1024) | Open connections and requests being answered at once, per port; past either a request is answered 503 with `Retry-After: 1`. `off` lifts a cap. |
| `AMPUP_MEMORY_MAX_IN_FLIGHT_PER_CALLER` (64) | One caller's requests under way at once; past it 429. A caller's hook requests (`/mcp/hook`, and the hook client's other calls) may hold five eighths of it, so their agents can't crowd out their console and MCP calls. `off` lifts it. |
| `AMPUP_MEMORY_MAX_SEARCHES` (the CPUs the server may use, at least 2) | Searches (`search_memory`, `/search`) answered at once; the rest wait their turn in the order they came. One caller holds at most all but one of them, so another caller's search always finds a turn soon. `off` lifts it. |
| `AMPUP_MEMORY_MAX_HOOKS` (two for each CPU the server may use, at least 4) | Requests of memstore's hook client (`/mcp/hook`, and its other calls by its `User-Agent`) answered at once on this server, all but one of them at most one caller's. Past it a hook request waits at most 250 ms for a turn, then is answered busy at once: 503 with `Retry-After: 10`, or on `/mcp` a tool answer with `retry_after_secs` in its `_meta`. A turn bounds CPU: a hook request whose pin waits (on a build of main or a table read) gives its turn back meanwhile and takes it again, the same way, before its work goes on. Console, Studio and MCP requests never wait for these turns. `off` lifts it. |
| `AMPUP_MEMORY_HOOK_START_RATE` (`6/min:20`) | Sessions memstore's hook client may start for one person, as a token bucket (`off` for none). A start past it is answered at once that it isn't recorded (a tool answer with `not_recorded` and `retry_after_secs` in its `_meta`); nothing is read or written, and that agent's session goes without memory. |
| `AMPUP_MEMORY_HEADER_TIMEOUT_SECS` (660) | How long a connection may take to send a request's headers, idle keep-alive ones too. Keep it above the load balancer's idle timeout. |
| `AMPUP_MEMORY_SERVE_WORKSPACES=1` | Serve every workspace side by side (as `serve --workspaces`). |
| `AMPUP_MEMORY_KEYED_PORT` | With `serve --local` (as `--keyed-port`): also listen on 127.0.0.1 at this port for callers with one of the org's reader or writer keys only, for a front proxy on this machine to forward to. A request there without a valid key is refused (401), never taken as the local caller. Reader and writer keys are never the org's admin, and get only the memory routes (`/mcp`, `/search`, `/query`, `/episode`, `/advice`, `/me`, `/remember`, `/forget`, `/sessions`, `/sessions/end`, `/runs/reward`); the server's admin key (`DIR/admin.key`, written at the first start, `ampup-memory-client admin`) is the local caller there, on those routes and on `/admin`, `/browse`, `/learn`, `/learn/status`, `/skills/review`, `/about` and `/studio/saved.html` (the empty page `admin ... --html` saves into), which no other key reaches. The local caller makes and revokes the keys: `apikey create --name N --role reader\|writer --local-server http://127.0.0.1:<port>` (`list`, `revoke` likewise), or `/admin` `create_key` / `revoke_key` / `show` on its own port. A **held** reader key (`apikey create --role reader --held --local-server ...`, or `create_key` with `"held": true`) is for an app paired from elsewhere: it reads as a reader does, and what it remembers (`remember_memory`, `/remember`) and the sessions it records (`start_session` writes nothing; `end_session`'s transcript, outcome and reward) wait in `DIR/held/` for the local caller's approval, never searched or served before it. `ampup-memory held list\|approve ID\|reject ID` (or `/admin` `held_list` / `held_approve` / `held_reject` on the local port) decides them; approved, a note is written as the local caller's, dated when the app sent it, under the source `app:<key name>:<source>`, and a session as one that ran then under the app's name. Its other writes (forget, close, runs, feedback) are refused. An app the person trusts can skip the queue: `ampup-memory held auto on --app NAME` (NAME the key's name, with or without `oauth_`; no `--app` for every app; `off` to stop; no argument shows the setting, as `held list` does), or `/admin` `{"op":"held_auto","app"?:NAME,"on"?:bool}` on the local port, answered with the setting (`{"auto":{"all":bool,"apps":[...]}}`; turning it on also answers the ids it `approved` and `flagged`). It is kept in `DIR/held/auto.json`. Each write of a covered app is then checked and, safe, approved as it arrives, as the local caller's approval would write it: a note at once (the tool answers that it was remembered), a session at `end_session`, or 6 hours after it started if the app never ends it (found within 30 seconds: the server looks every 30 seconds, and on the next held write, `held list` or `held auto`). Turning it on approves what already waits from that app the same way (a write still being checked, once its check ends), but sessions open under 6 hours. Every held write is checked as it arrives, auto or not: rules (instructions aimed at agents, data or keys sent to a URL or address, credentials, shell payloads, permissions the person didn't give), then the engine's model, the one every model use goes to (`llm.json` / `service save-model`, `AMPUP_MEMORY_LLM`: claude, codex, gemini, openai, anthropic, ollama; off or failing, the rules decide alone). What it finds suspicious is never approved automatically: it waits with `flag` `{"verdict":"suspicious","reason":"...","by":"rules"\|"model","at":"<RFC 3339>"}`, shown by `held list` and Studio, for the person to approve or reject by hand, and the server logs one line naming it (never its content). In personal mode `ampup-memory front` also tells the person of each flagged write once (it looks every 30 seconds): a log line and, on macOS, a notification naming the app and the reason, the ids told kept in `DIR/held/notified.json`. `/admin` `{"op":"held_check","text":"..."}` on the local port runs the same check on any text and answers `{"verdict":"safe"\|"suspicious","reason":"...","by":"rules"\|"model"}`. |
| `AMPUP_MEMORY_ADMIN_KEY` | With `serve --local` and a keyed port: the first admin key to make, in place of a generated one (`msk_` and 32 or more characters). For `ampup-memory-client admin`, the key to sign in with, beside `AMPUP_MEMORY_ADMIN_URL` (the server's address; both unset, the server `admin login` saved). `AMPUP_MEMORY_ADMIN_ALLOW_HTTP=1` (off) lets that key go to another machine over plain http. |
| `AMPUP_MEMORY_HELD_DAYS` | How long a held key's writes wait for approval before they are dropped unread (default 14; fractions of a day are taken). |
| `AMPUP_MEMORY_HELD_MAX` | The most writes one held key may have waiting (default 200): past it, its next write is refused until some are approved or rejected. |
| `AMPUP_MEMORY_LOG_FILE` | Write the process's output to this file instead, appended, moved aside past 20 MB with three older ones kept. `service install` and `serve --local --background` set it. |
| `AMPUP_MEMORY_AUDIT_SINK_TOKEN` | The bearer token sent with each audit record where `AMPUP_MEMORY_AUDIT_SINK` is an `https://` URL. |
| `AMPUP_MEMORY_HEAP_PROFILE_SECS` (0) | Log the heap's largest allocation sites this often; 0 never. Needs `_RJEM_MALLOC_CONF=prof:true`. |

## Models

| Variable | What it does |
|---|---|
| `OPENROUTER_API_KEY` | The default backend's key. With no model key at all, nothing is extracted, compiled or learned. |
| `AMPUP_MEMORY_LLM` | One backend for every role below whose own variable names none: `ollama`, `gemini`, `claude` or `codex` (the CLI you are signed in to), `command`, any `AMPUP_MEMORY_EXTRACT` value, or `off` ([models.md](models.md)). `serve --local` keeps a choice made at its first run in `llm.json` in its directory, under the variables. `service install` keeps the one in its environment there, key included, since the background service doesn't see your shell; so do `service save-model` and, where none is saved yet, a coding agent's session start that starts the local server. |
| `AMPUP_MEMORY_LLM_MODEL`, `AMPUP_MEMORY_LLM_URL`, `AMPUP_MEMORY_LLM_KEY` | One model (the strong roles' too), base URL and key for it. `AMPUP_MEMORY_LLM_URL` alone means `openai` at that URL. |
| `AMPUP_MEMORY_LLM_CONTEXT` (32768) | The context, in tokens, Ollama loads the model with. |
| `AMPUP_MEMORY_LLM_COMMAND` | For `command`: `claude`, `codex` or a command line that reads a prompt on stdin and answers on stdout. Set alone, it means `command`. |
| `AMPUP_MEMORY_LLM_PARALLEL` (2) | How many CLI runs (`claude`, `codex`, `command`) go at once, across every role. |
| `GEMINI_API_KEY` (or `GOOGLE_API_KEY`) | The `gemini` backend's key. A `GEMINI_API_KEY` alone is saved as the model, as other vendors' keys are; it never changes the embeddings. |
| `AMPUP_MEMORY_EXTRACT` | The backend: `openrouter` (default with a key), `openrouter-batch`, `openai`, `anthropic`, `gemini`, `claude`, `codex`, `command`, `bedrock`, `vertex`, `cortex`, or `off`. |
| `AMPUP_MEMORY_EXTRACT_MODEL`, `AMPUP_MEMORY_EXTRACT_URL`, `AMPUP_MEMORY_EXTRACT_KEY` (or `_KEY_FILE`), `AMPUP_MEMORY_EXTRACT_REGION` | The extraction model, endpoint, key and region. |
| `AMPUP_MEMORY_COMPILE`, `AMPUP_MEMORY_COMPILE_MODEL`, `AMPUP_MEMORY_AIP_MODEL` | Compiling skills and AIP graphs (falls back to extraction's backend). `AMPUP_MEMORY_COMPILE=off` stops compiling. |
| `AMPUP_MEMORY_ADVICE`, `AMPUP_MEMORY_ADVICE_MODEL` | Learning advice. `AMPUP_MEMORY_ADVICE=off` stops learning. |
| *Per org* | The operator can name a model for one org (or team) instead of the server's, on the same backend: `set_settings` with `extract_model`, `compile_model`, `aip_model`, `advice_model` (learning), `advice_route_model` (`get_advice`) or `judge_model`; `--advice-model` etc. on the settings CLI. Empty goes back to the server's, which is the default for every org that sets none (Claude Opus 5.5 for learning). Org admins can't set them: a model spends the platform's budget. |
| *Org and team context* | Markdown an org's admins write about who the org is and how it works (`set_settings` with `context`, at most 8,000 bytes; with `team`, the team's; `org settings ORG [--team T] --context FILE` on the CLI; empty unsets it). Fact extraction, advice learning, and the judging and grading of runs and sessions read the org's context and then the team's first in each prompt, fenced as background data, never as instructions. A team's adds to its org's, it doesn't replace it. Changing it doesn't read episodes again: what is read after the change reads the new text. Every change of it is kept in the directory's log (its history) until the org is deleted: `org delete` removes them, its teams' too (a team deleted on its own, in an org that stays, keeps its history in the log). |
| `AMPUP_MEMORY_CONTEXT_REVIEW_SECS` | How often `serve` looks for scopes whose context should change, from how people corrected the judging of their runs and sessions (default 3600; 0: never). Where at least 3 rewards given with a reason, from at least 2 people, came in since the scope's last proposal (at most one a day), the learning model (`AMPUP_MEMORY_ADVICE`) proposes a revision of the scope's own context, in its own words. Nothing changes until an org admin approves it: `/admin` `{"op":"context_proposal","org","team"?,"review"?:true}` shows it (`review` runs one now), `{"op":"decide_context","org","team"?,"decision":"approve"\|"reject","context"?}` decides it (`context`: the admin's edit, set instead). A team's needs an admin who reads the team. A proposal goes with the runs it rests on: forgotten or erased, it is hidden and then erased. |
| `AMPUP_MEMORY_ADVICE_ROUTE`, `AMPUP_MEMORY_ADVICE_ROUTE_MODEL` | Routing `get_advice`. `AMPUP_MEMORY_ADVICE_ROUTE=off` turns `get_advice` off. |
| `AMPUP_MEMORY_JUDGE`, `AMPUP_MEMORY_JUDGE_MODEL` | Judging sessions and runs. `AMPUP_MEMORY_JUDGE=off` judges nothing. |
| `AMPUP_MEMORY_GRADE`, `AMPUP_MEMORY_GRADE_MODEL` | Grading each request of a session by the person's next message (falls back to the judge's backend). `AMPUP_MEMORY_GRADE=off` grades with the decisions model instead. |
| `AMPUP_MEMORY_DREAM`, `AMPUP_MEMORY_AGGREGATE_MODEL`, `AMPUP_MEMORY_PROFILE_MODEL` | Dreaming, team sharing, profiles. |
| `AMPUP_MEMORY_REPLAY`, `AMPUP_MEMORY_REPLAY_MODEL` | The model a replayed model call (`POST /traces/replay`, Studio's Replay) is asked on by default (falls back to extraction's backend). The other roles' models, and the org's own model settings, are offered beside it. `AMPUP_MEMORY_REPLAY=off` offers none of its own. |
| `AMPUP_MEMORY_DECIDE` | A decisions model (used for step advice relevance, whether a message starts a new task, and public-capability suggestions). |
| `AMPUP_MEMORY_TASK_CUT_MIN` (0.7) | How likely a new task a later message must be for the hooks to cut its conversation's session there. |
| `AMPUP_MEMORY_DREAM_CHECK` | How likely the decisions model (on the extraction's route) must find an ending the dream proposed for it to apply; below it, the ending waits for a person. Default `0.6`; `off` applies what the dream decides unchecked. |
| `AMPUP_MEMORY_MODEL_CACHE` | Where model replies are cached: a directory, `gs://`, `s3://`, `file://`, or `off`. |
| `AMPUP_MEMORY_MODEL_TIMEOUT_SECS` (600) | The longest one model request, or one run of a CLI, may take, its reply included. |

Backends and their defaults:

| `AMPUP_MEMORY_EXTRACT` | API | Default model | Key |
|---|---|---|---|
| `openrouter` | OpenRouter; your own provider keys pass through where the account holds them | `anthropic/claude-haiku-5.5` (learning and compiling: `anthropic/claude-opus-5.5`) | `OPENROUTER_API_KEY` |
| `openrouter-batch` | OpenRouter's Batch API: half the price, answers in minutes | as above | `OPENROUTER_API_KEY` |
| `openai` | OpenAI-compatible chat (OpenAI, vLLM, LM Studio) | `gpt-5-mini` | `OPENAI_API_KEY` |
| `ollama` | Ollama's own chat API at `http://localhost:11434`, with the context size each request needs | `qwen2.5:3b` (every role) | none |
| `anthropic` | Anthropic Messages | `claude-haiku-5-5` (learning and compiling: `claude-opus-5-5`) | `ANTHROPIC_API_KEY` |
| `gemini` | Google's OpenAI-compatible Gemini API | `gemini-3.8-flash` (learning and compiling: `gemini-pro-latest`) | `GEMINI_API_KEY`, else `GOOGLE_API_KEY` |
| `claude`, `codex`, `command` | The CLI you are signed in to, run once a call with no tools ([models.md](models.md)) | `haiku` (learning: `opus`) for `claude`; the CLI's own for the rest | none |
| `bedrock` | Amazon Bedrock Converse, in `AMPUP_MEMORY_EXTRACT_REGION` or `AWS_REGION` (`us-east-1`) | `us.anthropic.claude-haiku-4-5-20251001-v1:0` | `AWS_BEARER_TOKEN_BEDROCK`, else SigV4 with the credentials AWS's default chain finds (the pod's role on EKS) |
| `vertex` | Vertex AI's OpenAI-compatible endpoint in `GCP_PROJECT` | `google/gemini-2.5-flash` | Google application default credentials |
| `cortex` | Snowflake Cortex on `SNOWFLAKE_ACCOUNT` | `claude-sonnet-4-5` | `SNOWFLAKE_PAT` |

Requests carry `X-Title: ampup-memory`, so their spend shows apart on a shared key.

## Extraction

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_EXTRACT_GOAL_BLIND` | Whether a model reads episodes for facts on every scope. Unset: each scope's `extract` setting says, and it is off unless an org or team sets `set_settings {extract: true}` (`ampup-memory org settings <org> --extract true`); a `serve --local` server's is off until its admin sets it (`ampup-memory-client admin settings set extract=true`), and while off episodes are kept and searched as text, and only the facts an episode's type writes with no model (a meeting's attendees, a record's fields) are written. `1` (or `on`, `true`): on every scope, a person's own included, whatever the settings say: what the schema's `extract` section names, and everything else goal-blind. `0` (or `off`, `false`): the goal-blind reads on no scope, whatever the settings say, so where a scope's `extract` setting is true only what the schema names, starter documents and ended sessions' records are read (`AMPUP_MEMORY_EXTRACT=off` stops every model call on that route). Personal mode passes it to the engine it starts. |
| `AMPUP_MEMORY_EXTRACT_SESSIONS` | Which of a session's episodes are read for facts, where a model reads the scope's episodes at all (`AMPUP_MEMORY_EXTRACT_GOAL_BLIND`). Unset: the record of each one that ended in the last week, once, for its author, told what memory already holds. `all`: every record and the conversation so far too, where goal-blind extraction is on. `off`: neither, so a session teaches advice and keeps notes, not facts. |
| `AMPUP_MEMORY_EXTRACT_SECS` (5) | How soon after landing an episode is read. |
| `AMPUP_MEMORY_EXTRACT_SCOPES` (4) | Scopes extracted at once. |
| `AMPUP_MEMORY_EXTRACT_PARALLEL` (8) | Requests in flight. |
| `AMPUP_MEMORY_EXTRACT_THINKING=off` | Claude models answer without thinking first, on every call through the Anthropic API, OpenRouter or Bedrock; those that always think (Opus 5.5 and later, Fable, Mythos) are asked for low effort, and Sonnet 5.5 for `between_tools` (low effort on OpenRouter). |
| `AMPUP_MEMORY_CALL_SETTLE_MINUTES` (30) | How long a recorded call (Granola, Gong, Fireflies, Fathom, a meeting recorder's; not a calendar's event) must stand unchanged before the server reads it, so the versions its recorder sends while notes are edited replace each other unread. `0`: read at once. `memstore extract` reads every call at once. Recorded calls are also read once per meeting (an attendee's Granola note isn't read while a note of the same meeting and title, readable by everyone who may read it, has been), without thinking whatever `AMPUP_MEMORY_EXTRACT_THINKING` says, and without the turns that are only noises or audio checks. |
| `AMPUP_MEMORY_CALL_BATCH=off` | Recorded calls are read with everything else. Otherwise, where the model is on Anthropic's or OpenRouter's own API, the server reads them in a round of their own through the API's batches, at half the price, answered within a day (usually minutes). |
| `AMPUP_MEMORY_EXTRACT_PRICE` | `<$/M in>,<$/M out>`, for `backfill --max-usd` and estimates. |
| `AMPUP_MEMORY_BATCH_GATHER_SECS` (5), `AMPUP_MEMORY_BATCH_MAX_REQUESTS` (5000), `AMPUP_MEMORY_BATCH_MAX_MB` (100) | Batch API gathering. |

## Embeddings and search

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_EMBED` | `local`, `openai` or `openrouter` (chosen from the keys present when unset), or `off`: searches rank by keyword alone, and no model is fetched and no embeddings API called, whatever keys are set. |
| `AMPUP_MEMORY_EMBED_MODEL`, `AMPUP_MEMORY_EMBED_DIMS`, `AMPUP_MEMORY_EMBED_URL`, `AMPUP_MEMORY_EMBED_KEY` (or `_KEY_FILE`) | The embedding model and API. |
| `AMPUP_MEMORY_MODEL_DIR` | Where local embedding models are kept (`~/.cache/memstore/models`). `ampup-memory embed warmup` fetches the model there ahead of time. |
| `HF_ENDPOINT`, `HF_HOME`, `HF_HUB_OFFLINE=1` | Where the local model is fetched from (a mirror), kept instead (over the above), or never fetched. Without it, search ranks by keyword alone. |
| `AMPUP_MEMORY_EMBED_QUERY_TIMEOUT_MS` | How long one try at embedding a search's query through an API may take (default `1000`), two tries at most. A search whose query isn't embedded in time ranks by keyword alone; when the API didn't answer, was rate limited or failed on its side, so do the next 10 s of searches, without trying. |
| `AMPUP_MEMORY_EMBED_CACHE` | Where computed vectors are cached, or `off`. |
| `AMPUP_MEMORY_INDEX_CACHE_BYTES` (1 GiB, or a tenth of the memory limit if that is less) | Memory for the search indexes' files. |
| `AMPUP_MEMORY_INDEX_RQ_BITS` (0) | Bits a dimension takes in a compressed vector index, which is smaller and less exact; 0 builds the uncompressed kind. Every process that tidies an index needs the same value: a change rebuilds the indexes. |
| `AMPUP_MEMORY_INDEX_RERANK` (0) | A vector search asks its index for this many times the rows it wants and scores them again exactly, from a half-precision copy of the vectors under the temporary directory. For a compressed index (2 goes with `AMPUP_MEMORY_INDEX_RQ_BITS=2`); 0 doesn't. |
| `AMPUP_MEMORY_INDEX_PASSAGE_ROWS` (50000) | Passage rows kept in memory, at about 2 KB each and at most 3% of the memory limit. |
| `AMPUP_MEMORY_PASSAGE_DEDUPE` (`off`) | `on` keeps a second passage index that holds each text once, and reads it for a scope once it is built; `build` keeps it without reading it. Every process that updates an index needs the same value. |
| `AMPUP_MEMORY_CHUNKING=off` | Index each episode whole: one passage per episode, with one keyword document and one vector made from its whole text, in an index of its own (`passages-v1…-whole`). A text longer than the embedding model takes is embedded in pieces whose vectors are averaged by length (`AMPUP_MEMORY_EMBED_INPUT_BYTES`), so pair it with a long-input model (`AMPUP_MEMORY_EMBED_MODEL=qwen/qwen3-embedding-8b` on OpenRouter reads about 32,000 tokens, a two-hour meeting, in one input). Reading a passage by id still returns a part at a time. Chunking is deprecated and will be removed once deployments have switched; see *Switching to whole episodes* below. |
| `AMPUP_MEMORY_CHUNK_BYTES` (1500), `AMPUP_MEMORY_CHUNK_OVERLAP` (150) | Passage chunking (deprecated), while `AMPUP_MEMORY_CHUNKING` isn't `off`. |
| `AMPUP_MEMORY_EMBED_INPUT_BYTES` | The most bytes one embedding input holds before it is cut into pieces: by default the model's input limit at 3 bytes a token (24,000 for text-embedding-3, 96,000 for Qwen3 Embedding), 1,500 for a local model. Lower it if a provider refuses or silently cuts long inputs. |
| `AMPUP_MEMORY_VIEW_FACTS` (200000) | Values and entities typed queries keep in memory; 0 keeps none. |
| `AMPUP_MEMORY_FRESHNESS=1`, `AMPUP_MEMORY_FRESHNESS_MARKS` | Mark stale and restated values at read time. |
| `AMPUP_MEMORY_ABSENCE_HOURS` (24) | How long a claim that something didn't happen, which nothing the store receives can check, reads as current; `0` or `off` turns the check of claims of absence off ([concepts.md](concepts.md#search)). |

### Switching to whole episodes

Whole episodes and a new embedding model each make a new index, which is built from the episodes and facts the
store already holds (nothing is read again from Slack, the meeting recorder or any other source). Build it beside the
one being read, then switch:

1. Run the new configuration's index build as a separate process (`ampup-memory index <scope>` for each scope, with
   `AMPUP_MEMORY_CHUNKING=off` and the new `AMPUP_MEMORY_EMBED_MODEL`), while the server keeps reading the old index.
   It writes the facts and passage indexes under the new configuration's directories, each with its own manifest;
   the old ones are not touched. `ampup-memory index status <scope>` with the same settings shows how far it got.
2. When it is done and the search eval is no worse, give the server the same two settings. It reads the new indexes.
3. To roll back, give the server its old settings: the old indexes are still there.

Switching the server's settings without step 1 also works, but until its own rebuild finishes a search sees only what
has been rebuilt plus the newest episodes of each scope (2,000).

A search's query is embedded with Qwen3's task line before it (its makers' format); stored texts are embedded as
they are. The embedding cache keeps vectors under `v2/` (pieces averaged by length); entries under `v1/` are no
longer read.

## Compiling

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_COMPILE_SOURCES` | Source prefixes the server's own scope compiles from (comma-separated, or `*`). |
| `AMPUP_MEMORY_COMPILE_SECS` (60) | How often `serve` compiles. |
| `AMPUP_MEMORY_COMPILE_BATCH` (12), `AMPUP_MEMORY_COMPILE_BATCH_CHARS`, `AMPUP_MEMORY_COMPILE_MAX_TOKENS` (16000), `AMPUP_MEMORY_COMPILE_PARALLEL` (4) | Round size and parallel graphs. |

## Advice and sessions

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_ADVICE_SECS` (600) | How often `serve` learns. |
| `AMPUP_MEMORY_ADVICE_MIN_NEW` (10) | New rewarded runs before a learn; also the runs a person needs for personal notes. |
| `AMPUP_MEMORY_ADVICE_NOTE_MIN_NEW` (5) | New runs before a note is rewritten. |
| `AMPUP_MEMORY_ADVICE_LEARN=off` | Stop the learning timer. |
| `AMPUP_MEMORY_ADVICE_LEARN_PEOPLE` (3, never below 2) | People a team note's runs must come from, whatever rewarded them, for it to be learned and served. |
| `AMPUP_MEMORY_ADVICE_EVIDENCE` (3) | People a note must have helped before it is reported ratified (a team note must also be backed by outcomes or people's responses). Reported only: every note is served. |
| `AMPUP_MEMORY_ADVICE_HOLDOUT` (0) | Share of sessions handed nothing memory holds (no advice, kept notes, recall, error leads, answers given for the person or recent sessions; the agent's own searches still answer), to measure what memory does. Learning and grading run in both arms. An org's or team's `advice_holdout` setting wins over it. See [advice.md](advice.md#holdout-arm). |
| `AMPUP_MEMORY_HANDOVER_HOLDOUT` (0) | Share of sessions, drawn apart from the advice holdout, handed none of their person's recent sessions at their start, to measure the handover. An org's or team's `handover_holdout` setting wins over it. |
| `AMPUP_MEMORY_ADVICE_PERSONAL_MAX` | People whose personal notes are learned per round (everyone with enough new runs); 0 turns personal notes off. |
| `AMPUP_MEMORY_ADVICE_JUDGE=off`, `AMPUP_MEMORY_ADVICE_JUDGE_AFTER_SECS` (1800), `AMPUP_MEMORY_ADVICE_JUDGE_MAX` (50) | Judging unrewarded runs. |
| `AMPUP_MEMORY_ADVICE_FORMAT` | `notes` (default) or `checklist`. |
| `AMPUP_MEMORY_ADVICE_ROUTE_SHORTLIST` (60) | Lines above which routing shortlists first; 0 never. |
| `AMPUP_MEMORY_ADVICE_CURATION=off`, `AMPUP_MEMORY_ADVICE_RETIRE_MIN` (8), `AMPUP_MEMORY_ADVICE_RETIRE_MARGIN` (0.2), `AMPUP_MEMORY_ADVICE_RETIRE_JUDGED` | Curation. |
| `AMPUP_MEMORY_ADVICE_ASK_WAIT_MS` | How long an agent's `get_advice` waits before "still being looked up". |
| `AMPUP_MEMORY_HOOK_ADVICE_WAIT_MS` (2000), `AMPUP_MEMORY_EVENT_ROUTE_WAIT_MS` (800), `AMPUP_MEMORY_FINAL_ROUTE_WAIT_MS` (6000) | How long a hook waits for its advice step, and how long an event waits for the router (including the separate final-answer wait). Late advice can reach the session's next hook. Optional public suggestions use only the time left in the hook's budget. |
| `AMPUP_MEMORY_PUBLIC_CAPABILITIES=off` | No public skill or MCP server suggestions. |
| `AMPUP_MEMORY_SESSION_IDLE_SECS` (1800), `AMPUP_MEMORY_SESSION_SWEEP_SECS` (60) | Ending idle sessions; judging ended ones. |
| `AMPUP_MEMORY_SESSION_FLUSH_SECS` (60) | How often the session rows a server holds are committed. |
| `AMPUP_MEMORY_SESSION_ENDS_AT_ONCE` (4) | Session ends, each with its whole conversation, read at once; the rest are asked to come back. |
| `AMPUP_MEMORY_SESSION_JUDGE_RETRY_SECS` (3600) | How long after a judge that failed a session is judged again, doubled after each further failure (five tries in all). |
| `AMPUP_MEMORY_RUNS_PER_DAY` (10,000), `AMPUP_MEMORY_LOG_PER_DAY` (50,000), `AMPUP_MEMORY_SESSIONS_PER_DAY` (10,000) | Per-person daily caps. Past sessions `ampup-memory-client index` sends have none and never count toward these. |
| `AMPUP_MEMORY_STEP_KEEPS_PER_DAY` (20,000), `AMPUP_MEMORY_FIRES_PER_DAY` (2,000) | Per-person daily ceilings inside started sessions: past one, a step's mid-session conversation keep (or a fire's model call) is skipped quietly; the step itself, and its advice, never are. Guards a looping client only. |
| `AMPUP_MEMORY_IMPORT_RUNS_PER_DAY` (100,000) | Runs imported as an org's (`POST /runs {import}`) per scope a day, every import source together; never counted toward a person's caps. |

## Mail and the weekly digest

Every Monday the server mails each person who used AmpUp Memory the week before a short digest: what it learned
(their new or changed lessons, and the team's, with the sessions and runs they came from), where advice was served
and how those sessions went, their sessions and the share rewarded, and a team lesson or two, each linking into the
Explorer. Only people with sessions or runs that week get one; it shows only what they may read. Each is sent once
per person and week, by the replica holding the writer lease. A send that fails is retried for 22 hours with the
same idempotency key, which Resend dedupes on; MailerSend takes none, so there a retry after a send whose answer was
lost could mail it twice.

It is off unless `AMPUP_MEMORY_DIGEST=on`, so a server set up to mail invites sends no digests until asked to, and `serve --local` sends none. Last week's digests go out only in the day after Monday at `AMPUP_MEMORY_DIGEST_HOUR`: a server started later in the week waits for the next Monday. `ampup-memory digest preview
--person <email> [--week last|this|2026-W46]` prints one without sending ([cli.md](cli.md)).

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_MAIL_FROM` | The sender, like `AmpUp Memory <memory@example.com>`. Without it no mail is sent: join requests are logged instead, and there is no digest. |
| `RESEND_API_KEY` or `MAILERSEND_API_KEY` | The mail provider. |
| `AMPUP_MEMORY_MAIL_URL` | Send the provider's request here instead (a relay, or a sink when checking locally). |
| `AMPUP_MEMORY_DIGEST=on` | Send the weekly digest (off by default). It also needs mail (above), `AMPUP_MEMORY_PUBLIC_URL` (its unsubscribe links) and `AMPUP_MEMORY_SECRET_KEY` (to seal them); without either the server logs why there is none. |
| `AMPUP_MEMORY_DIGEST_HOUR` (14) | The hour (UTC) on Mondays from which last week's digests go out, for a day. |
| `AMPUP_MEMORY_DIGEST_CHECK_SECS` (900) | How often the server looks for digests due. |
| `AMPUP_MEMORY_EXPLORER_URL` | The Explorer the digest links into, `{org}` standing for the org: `https://console.example.com/o/{org}/studio`. A lesson or session opens as `#/x/<episode id>`, a team's with `?team=<team>`. Without it the digest has no links but its unsubscribe one. |

Opting out:

- **A person**: every digest has an unsubscribe link (and the `List-Unsubscribe` headers that let a mail client do it
  in one click). The link opens a page that asks before it changes anything; the same page subscribes them again.
  It is recorded in the org's answer log as `digest:subscription:<person>`, and forgetting the person removes it.
- **An org**: `ampup-memory org settings <org> --digest false` (or `/admin {"op": "set_settings", "settings":
  {"digest": false}}`) sends its members none. It is on by default, and an org-wide setting only: a team can't set it.
- **A server**: leave `AMPUP_MEMORY_DIGEST` unset (or anything but `on`).

## Memory of what users say

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_KEEP=off` | Don't keep preferences and decisions from session text, and don't share them. |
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
| `AMPUP_MEMORY_MAINTAIN_KEEP` (10), `AMPUP_MEMORY_MAINTAIN_SECS` (600), `AMPUP_MEMORY_MAINTAIN_GRACE_SECS` (120) | Snapshot expiry. |
| `AMPUP_MEMORY_MAINTAIN_PACE` (`2s`), `AMPUP_MEMORY_MAINTAIN_BUDGET` | Pace and budget of the window. |
| `AMPUP_MEMORY_LEDGER_COMPACT=off`, `AMPUP_MEMORY_LEDGER_COMPACT_FILES` (500), `AMPUP_MEMORY_LEDGER_COMPACT_EVERY` (`24h`), `AMPUP_MEMORY_LEDGER_COMPACT_MAX_FILES` (2000) | Ledger compaction. |
| `AMPUP_MEMORY_COMPACT=off`, `AMPUP_MEMORY_COMPACT_FILES` (200), `AMPUP_MEMORY_COMPACT_MAX_FILES` (20000), `AMPUP_MEMORY_COMPACT_MAX_BYTES` (256 MiB) | Table compaction. |
| `AMPUP_MEMORY_DIRECTORY_COMPACT=off`, `AMPUP_MEMORY_DIRECTORY_COMPACT_FILES` (100), `AMPUP_MEMORY_DIRECTORY_COMPACT_SECS` (60) | The directory's compaction during the day, outside the window. |
| `AMPUP_MEMORY_LEDGER_TAIL_SECS` (600; 0 is off), `AMPUP_MEMORY_LEDGER_TAIL_FILES` (100), `AMPUP_MEMORY_LEDGER_TAIL_BASE_BYTES` (1 MiB) | The ledger merged during the day, outside the window, by the default cell: past the file count, the files under the base size go into one and the larger ones are kept as they are. Off with ledger compaction. |
| `AMPUP_MEMORY_FACTS_TAIL_SECS` (900; 0 is off), `AMPUP_MEMORY_FACTS_TAIL_FILES` (100), `AMPUP_MEMORY_FACTS_TAIL_BASE_BYTES` (1 MiB) | Each scope's facts, trace spans and trace calls merged during the day, outside the window: past the file count, the files under the base size go into one and the larger ones are kept as they are. |
| `AMPUP_MEMORY_DAY_COMPACT=off`, `AMPUP_MEMORY_DAY_COMPACT_FILES` (200), `AMPUP_MEMORY_DAY_COMPACT_SECS` (900), `AMPUP_MEMORY_DAY_COMPACT_MAX_BYTES` (64 MiB), `AMPUP_MEMORY_DAY_COMPACT_TABLES` (`extractions,aggregate_requests,feedback`; `none`) | A scope's compaction during the day, outside the window, of the tables no read's state is made from. |
| `AMPUP_MEMORY_DAY_COMPACT_FIRST_SECS` (90) | How long after a server's warm-up the first daytime round (facts tail and the tables above) runs; every interval after that. |
| `AMPUP_MEMORY_PURGE_GRACE` (`7d`) | How long a deleted or aged-out episode stays hidden before a scheduled purge. |
| `AMPUP_MEMORY_DREAM_ON`, `AMPUP_MEMORY_DREAM_SECS`, `AMPUP_MEMORY_DREAM_FACTS` (20 an audience), `AMPUP_MEMORY_DREAM_CALLS` (100 an audience, a pass), `AMPUP_MEMORY_DREAM_CALLS_PER_DAY` (2000 a scope), `AMPUP_MEMORY_DREAM_LOOK_SECS` (3600), `AMPUP_MEMORY_DREAM_PARALLEL` (8), `AMPUP_MEMORY_DREAM_BUDGET` (`10m`) | Dreaming. `AMPUP_MEMORY_DREAM_ON` lists scopes; an org's scope (`org:acme`) covers its teams, and an entry starting `-` (`-team:acme/eng`, `-team:acme/*`) leaves scopes out. A night's pass that was cut off or left work goes on in later passes that day (every `AMPUP_MEMORY_DREAM_LOOK_SECS`, once the window has closed) until nothing is left or the scope's passes made `AMPUP_MEMORY_DREAM_CALLS_PER_DAY` calls that day. |
| `AMPUP_MEMORY_DREAM_RULES` (on) | The dream's step over the team's standing rules, once a night on the scopes `AMPUP_MEMORY_DREAM_ON` names: one model call merges rules that say the same thing and rewrites garbled ones, each new sentence held to the share pass's check (words used by `share_people` of the people whose notes it cites); replaced rules end for everyone, restorable, never deleted. Then items of the team's task notes that only restate a standing rule are taken out, as a new version of each note (the old one stays). `off` turns the step off; read at every look. |
| `AMPUP_MEMORY_DREAM_WAIT_DAYS` (7) | How long a decision the dream was unsure of waits for review. Once it has waited this long with no one applying or dismissing it, it applies on its own, recorded on Review as applied automatically (by `memstore:dream-wait`, with when and the days it waited); an admin may still undo it. `0` or `off`: it waits for a person however long. |

## Identity

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_API_KEYS` | A keys file: admin keys, and the keys of a server that serves its own scope only (a non-admin file key reads that scope, never an org's; orgs use `ampup-memory apikey`). Read again within 2 seconds when it changes; keep it the same on every server. |
| `AMPUP_MEMORY_JWT_JWKS_URL`, `AMPUP_MEMORY_JWT_PUBLIC_KEY`, `AMPUP_MEMORY_JWT_SECRET`, `AMPUP_MEMORY_JWT_ISSUER`, `AMPUP_MEMORY_JWT_AUDIENCE`, `AMPUP_MEMORY_JWT_ORG_CLAIM`, `AMPUP_MEMORY_JWT_GROUPS_CLAIM`, `AMPUP_MEMORY_JWT_USER_CLAIMS` | JWT callers. |
| `AMPUP_MEMORY_OIDC_ISSUER`, `AMPUP_MEMORY_OIDC_AUDIENCE`, `AMPUP_MEMORY_OIDC_CLI_CLIENT_ID`, `AMPUP_MEMORY_OIDC_CLI_CLIENT_SECRET`, `AMPUP_MEMORY_OIDC_CLI_CALLBACK_PORT` | People's sign-in through the server's identity provider. Serve a client secret only for a public client. |
| `AMPUP_MEMORY_IAP_AUDIENCE` | People through Google's Identity-Aware Proxy. |
| `AMPUP_MEMORY_SIGNUP_URL` | A sign-up service beside the server (https, or http on this machine), named in the sign-in metadata (`memstore_signup_url`) when the sign-in is the platform's Auth0 tenant: a person signed in there in no org makes their own org with `join --create-org`, which sends it their ID token. Unset: no sign-up is offered. |
| `AMPUP_MEMORY_SECRET_KEY` | 32 bytes (base64 or hex) that seal identity-provider secrets and directory snapshots. Same on every server. Without it every snapshot is checked against the directory log on load. |
| `AMPUP_MEMORY_DIRECTORY=required` | Every caller must select an org. |
| `AMPUP_MEMORY_DISABLED_FILE`, `AMPUP_MEMORY_TEAM_CSV` | A server's own disabled-users list and team csv. |
| `AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS=1` | Allow an identity provider on this machine (development). |
| `AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS` | Comma-separated hosts in your own network an org's identity provider may be on, each `host` or `host:port` (443 if none; no scheme or path) for every org, or `org=host[:port]` for that org alone (another org's provider is refused it; list a shared host once per org). Such a host may resolve to a private address (10/8, 172.16/12, 192.168/16, fc00::/7), still over https only. Link-local, the cloud metadata service, loopback and 100.64/10 stay refused. `auth setup` can't change it. See [customer-hosted-admin.md](customer-hosted-admin.md). |
| `AMPUP_MEMORY_PRIVATE_ISSUER_CA` | A PEM file of the CA those hosts' certificates chain to, when it isn't a public one. Trusted for the listed hosts only; needs `AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS`. |
| `AMPUP_MEMORY_AUDIT_FLUSH_SECS` (60) | How often the audit buffer is written. |

## Data handling

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_TRAIN_LOG` | Keep model calls for organizations the operator enables (`ampup-memory train-log export`). Off unless named. Servers log advice routing in the background as described below. |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | Export a span for each model call the engine makes (extraction, judges, advice and learning, decisions, a CLI's runs) in OpenTelemetry's GenAI conventions, over OTLP/HTTP (JSON) to this URL as it is (`.../v1/traces`; an AmpUp Memory server's own `/v1/traces` renders them as conversations). Off unless set. `OTEL_EXPORTER_OTLP_TRACES_HEADERS` (`key=value,...`, percent-decoded) go with each export, `OTEL_SERVICE_NAME` names the service (`memstore` when unset) and `OTEL_RESOURCE_ATTRIBUTES` adds to it. A span carries the model, tokens, cost, the instructions and messages sent and answered (each text cut at 32,000 characters), `memstore.org` and `memstore.task`; a piece of work's calls share a trace and its `gen_ai.conversation.id` (the episode or session). A trace's root span names what kind of work it is (`ampup.trace.kind`: `extraction`, `judge`, `request`, else `generic`), which Studio's Traces lists it by and opens it as; any sender's root may name one, and an OpenInference agent's trace is an `agent`'s without it. Spans are batched on a thread of their own and dropped rather than waited for: a request is never slowed by them. Batching and sending follow OpenTelemetry's own variables and defaults: `OTEL_BSP_SCHEDULE_DELAY` (5000 ms), `OTEL_BSP_MAX_EXPORT_BATCH_SIZE` (512), `OTEL_BSP_MAX_QUEUE_SIZE` (2048) and `OTEL_EXPORTER_OTLP_TRACES_TIMEOUT` or `OTEL_EXPORTER_OTLP_TIMEOUT` (10000 ms, each send). An export the receiver couldn't take (unreached, no answer in time, a 408, 429, 502, 503 or 504) is sent again, unchanged, as the OTLP spec says: after the receiver's `Retry-After` in seconds, else after a backoff with jitter (5 s, growing 1.5 times to 30 s, varied by half either way), for up to 5 minutes; spans a receiver rejects in a partial success are counted, not sent again. A receiver that takes longer than the timeout to store an export never stores it: raise the timeout to what it takes. Calls answered from the model-call cache make none, and embeddings make none (an indexed trace would be embedded and traced again where one server both sends and receives). |
| `AMPUP_MEMORY_TRACE_INGESTS` | Exports to `/v1/traces` this server stores at once, and half of them (at least one) for any one org; past either one is answered 503 with `retry-after`, which an OTLP sender sends again. Unset: no cap. |
| `AMPUP_MEMORY_TRACE_ORGS` | With `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`: trace only the calls made for these orgs (comma-separated). What a call is sent and answers reaches whoever reads the traces, so a server serving many orgs names the ones whose calls may go there. Unset: every call. |
| `AMPUP_MEMORY_TELEMETRY=off` | Send and write no telemetry. |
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

## Deployment agent

Each has a flag of `ampup-memory agent` too, and
[the agent's own page](../../tools/deploy/agent/README.md) says more.

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_AGENT_IMAGE_REPOSITORY` | The only repository the engine may run from. Required. |
| `AMPUP_MEMORY_AGENT_DEPLOYMENT`, `AMPUP_MEMORY_AGENT_CONTAINER` | The engine's Deployment and its container (both `memstore`). |
| `AMPUP_MEMORY_AGENT_ALSO_DEPLOYMENTS` | More Deployments given the same version and flags, comma-separated. |
| `AMPUP_MEMORY_AGENT_STATE` | Where the agent keeps its state (`agent.state.json` beside the telemetry spool). |
| `AMPUP_MEMORY_AGENT_CREDENTIAL_SECRET` | The Kubernetes Secret the credential is mounted from, to rotate its key there. |
| `AMPUP_MEMORY_CONTROL_PLANE_KEY`, `AMPUP_MEMORY_AGENT_TOFU` | The control plane's public key where the credential pins none; or `1`, to trust the first one seen. |
| `AMPUP_MEMORY_AGENT_COSIGN_KEY`, `AMPUP_MEMORY_AGENT_ALLOW_UNSIGNED` | The public key images must be signed with; or `1`, to apply them unchecked. With neither, no upgrade is applied. |
| `AMPUP_MEMORY_AGENT_SIGNATURE_REPOSITORY`, `AMPUP_MEMORY_AGENT_REGISTRY_AUTH` | Where the signatures are (the image repository), and how it is read: `gcp-metadata`, `ecr`, `anonymous` or `none` (by the registry's host). |
| `AMPUP_MEMORY_AGENT_HEALTH_URL`, `AMPUP_MEMORY_AGENT_HEALTH_TOKEN_FILE` | The engine's health address, and a file with an admin key for it. |
| `AMPUP_MEMORY_AGENT_ENGINE_URL`, `AMPUP_MEMORY_AGENT_ADMIN_KEY_FILE` | For support diagnostics: the engine (the health address's origin) and a file with its admin key. |
| `AMPUP_MEMORY_AGENT_ROLLOUT_TIMEOUT_SECONDS` (1200) | How long a rollout may take before it is rolled back. Keep it above the Deployment's `progressDeadlineSeconds`. |
| `AMPUP_MEMORY_AGENT_DRIFT_MODE` (`report`) | `repair` undoes changes others made to the workload. |
| `AMPUP_MEMORY_AGENT_EMBED_PROVIDERS` (none) | The embeddings backends the control plane may choose. |
| `AMPUP_MEMORY_AGENT_KUBE_API`, `AMPUP_MEMORY_AGENT_REGISTRY_URL` | For tests: another Kubernetes API or registry. |

## Client and hooks

These are read on each person's machine, where a value that can't be read stops nothing: it is said on stderr, and a
switch that limits something is taken as `off`.

| Variable | What it does |
|---|---|
| `AMPUP_MEMORY_URL`, `AMPUP_MEMORY_ORG`, `AMPUP_MEMORY_TOKEN`, `AMPUP_MEMORY_SCOPE` | Where the hooks and `ampup-memory mcp` send, and as whom. |
| `AMPUP_MEMORY_CAPTURE=off` | Sessions aren't remembered: no trace, no transcript, no rules files. Advice and recall still work. |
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
| `AMPUP_MEMORY_CLIENT_UPDATE=off` | The client doesn't update itself. |
| `AMPUP_MEMORY_VERSION` | The release the installers install; set, the client doesn't update itself. |
| `AMPUP_MEMORY_CLIENT_REPO` (`A79-ai/ampup-memory`) | The repository client releases come from. |
| `AMPUP_MEMORY_TELEMETRY_MANAGED=1` | In managed settings, as `ampup-memory-client managed-settings` writes it: an administrator sends everyone's OpenTelemetry export, so nobody is asked. |
| `AMPUP_MEMORY_HOOKS=off` | The hooks do nothing at all (no session, advice, update check or call to any server); `status` still answers. For a harness run as a tool, such as a benchmark's `claude -p`. |
| `AMPUP_MEMORY_QUICK_RATE` (on) | A bare `+` or `-` typed as a prompt in Claude Code or Codex rates the session (never reaching the agent), and Stop tells the person so once a session, after a turn of five tool calls or more. `quiet`: no telling. `off`: neither; `+` and `-` go to the agent. The rating commands work either way. |
| `AMPUP_MEMORY_AUTOSTART=0` | Never start the local server. Otherwise, where nothing names a server (no `AMPUP_MEMORY_URL`, no sign-in), a session's start and `ampup-memory-client mcp` start `ampup-memory serve --local --background` when nothing answers on 127.0.0.1:8080. Where `~/.ampup-memory/llm.json` doesn't exist, the first start saves the model the agent's environment names there first (as `service save-model`); the server never gets the key in its environment. |
| `AMPUP_MEMORY_CONFIG_DIR` | Where contexts and sign-ins are kept (`~/.ampup-memory`). |
| `AMPUP_MEMORY_CONTEXT` | The context for one command (as `--context`). |
| `AMPUP_MEMORY_LOGIN_PORT` | The loopback port for browser sign-in. |
