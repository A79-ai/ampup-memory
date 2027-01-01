<p align="center"><img src="docs/assets/logo.svg" alt="AmpUp Memory logo" width="96" height="96"></p>

# AmpUp Memory: long-term memory for AI agents

[![CI](https://github.com/A79-ai/ampup-memory/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/A79-ai/ampup-memory/actions/workflows/ci.yml?query=branch%3Amain)
[![CodeQL](https://github.com/A79-ai/ampup-memory/actions/workflows/codeql.yml/badge.svg?branch=main)](https://github.com/A79-ai/ampup-memory/actions/workflows/codeql.yml?query=branch%3Amain)
[![License: Apache-2.0](https://img.shields.io/github/license/A79-ai/ampup-memory)](LICENSE)
[![Release](https://img.shields.io/github/v/release/A79-ai/ampup-memory?filter=v0.2.*&label=release&color=brightgreen)](https://github.com/A79-ai/ampup-memory/releases)
[![PyPI](https://img.shields.io/pypi/v/ampup-memory?label=PyPI%20ampup-memory&color=brightgreen)](https://pypi.org/project/ampup-memory/)
[![npm](https://img.shields.io/npm/v/ampup-memory?label=npm%20ampup-memory&color=brightgreen)](https://www.npmjs.com/package/ampup-memory)

AmpUp Memory is open-source long-term memory for AI agents and apps. It remembers each user across sessions, searches
what your team knows, and learns from past runs what to do next time. Use it from Python, TypeScript, an HTTP API or
MCP, or with a coding agent such as Claude Code or Codex. It runs on your laptop or in your cloud, and you don't have
to grade runs to use it. (The `ampup` package on PyPI is a different product; this one is `ampup-memory`.)

- **In an app:** `pip install "ampup-memory[local]"`, then [save and recall per user](#add-memory-to-an-app), with no
  server to start, no account and no API key.
- **With a coding agent:** the installer below. With Claude Code there's no API key to set.
- **Over MCP:** one entry, `npx -y ampup-memory mcp --local`, gives Claude Code and Cursor a memory they share on your
  machine, with no account or API key. The hosted server shares it [across machines](docs/guide/mcp.md).
- **In your own cloud:** memory is Apache Iceberg tables in your S3 bucket, Snowflake, Databricks or Google Cloud. Set
  `AMPUP_MEMORY_PLATFORM` and start the server ([self-hosting](docs/guide/self-hosting.md)).

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
```

Then see what your last 30 days of Claude Code sessions read twice:
[three commands](#2-index-your-claude-code-sessions-and-open-the-ui).

<p align="center"><img src="docs/assets/readme/learn-loop.gif" alt="Three past sessions each take the same two wrong turns before reaching the right answer. AmpUp Memory learns one advice note from them: when to use it, what worked in the runs that passed, and the wrong turn to avoid. The next session starts with that note and reaches the right answer without the wrong turns." width="820"><br><sub>How it works: it learns a note from your past sessions and gives it to the next one</sub></p>

**[Docs](https://docs.ampup.ai/ampup-memory/overview)** · **[Website](https://www.ampup.ai/ampup-memory)** ·
[Quickstart](https://docs.ampup.ai/ampup-memory/quickstart) · [Benchmarks](benchmarks/README.md)

**Status:** pre-1.0, Apache-2.0. AmpUp runs it in production as [hosted AmpUp Memory](https://memory.ampup.ai/?utm_source=github&utm_medium=readme).
The server releases often, so pin one: `AMPUP_MEMORY_VERSION` for the installer, or `ampup-memory-cli==<version>` on
PyPI ([releases](https://github.com/A79-ai/ampup-memory/releases)).

If it's useful to you, a star helps other people find it.

## Results on public benchmarks

<!-- generated:begin chart -->
<p align="center">
  <img alt="Accuracy without and with AmpUp Memory on six public benchmarks. DolphinBench 45.9% to 80.9% (+35.0, search tuned on the same requests). ORCA-bench 6.3% to 35.2% (+28.9). CRMArena-Pro 57.6% to 76.7% (+19.1). ALFWorld 79.1% to 97.8% (+18.7). SWE-ContextBench 27.6% to 30.6% (+3.0). τ²-bench banking 27.8% to 30.9% (+3.1, within noise)." src="benchmarks/results.svg" width="860">
</p>
<!-- generated:end chart -->

- **ORCA-bench:** root-cause accuracy 6.3% → 35.2% (**+28.9** pts, 95% CI [+20.4, +37.5]) at 26.3% lower cost per
  task (Claude Haiku 5.5, advice learned from 454 runs).
- **CRMArena-Pro:** CRM questions answered right 57.6% → 76.7% (**+19.1** pts, 95% CI [+14.5, +23.9]) at 49.6% lower
  cost per question (Claude Haiku 5.5 with SQL, advice learned from 660 runs).
- **DolphinBench:** assistant requests done right 45.9% → 80.9% (**+35.0** pts, 95% CI [+29.8, +40.2]) at about
  the same cost per task (Claude Haiku 5.5, advice learned from 180 runs). The search was tuned on the same requests;
  held out, it was +25.4.
- **Finding a fact in a long chat:** 94.2% on a 120-question LongMemEval-S sample and 97.1% on LoCoMo (Claude Opus
  5.5 answering and judging). In a separate 399-question LongMemEval-S run, answering from memory cut answering API
  costs by about 95% against putting the whole history in the prompt ([details](#how-it-compares)).

Every result, with its method, intervals, per-task scores and the harness that ran it, is in
[benchmarks](benchmarks/README.md).

## How it works

```mermaid
flowchart LR
    task([Agent starts a task]) -->|get_advice| advice[Advice for this kind of task]
    advice --> work[Agent does the work]
    work -->|"end_session: transcript"| judged{Judged from the transcript,<br>or rewarded}
    judged -->|"successful runs"| learned[Learned advice]
    learned --> advice
    sources[(Docs, chats, PRs, issues)] -->|extracted| facts[Facts that cite their source]
    facts -->|search_memory| work
```

- **Advice learned from outcomes.** Before each task, the agent asks for advice and gets one skill for that kind of
  task. Advice is learned from successful past runs. Before you have run history, it compiles a procedure from your
  docs.
- **No grading needed.** Send the transcript when a session ends. With a model configured, the server works out how it
  went from what the person said next (accepted or corrected), or a judge model reads the transcript. If you do have a
  signal, such as a test result, a merged PR or a thumbs-up, send it as a reward and it counts for more.
- **Facts with sources and permissions.** Notes, documents and conversations become searchable passages, and
  facts where you turn extraction on.
  Every fact cites its source and enforces source-level read permissions.
- **Storage you own.** Everything is kept as Apache Iceberg tables, in a catalog and bucket you run, or on your
  laptop with `serve --local`.

## See it

The Studio, AmpUp Memory's web UI, on sample data. It runs at <http://127.0.0.1:8080/studio/> with any local server.

**Advice learned from successful runs.** A team note learned from 16 runs by 4 people: when to use it, the steps,
the pitfall to avoid, and how often it was served and helped.

<p align="center"><img src="docs/assets/readme/advice.png" alt="The Studio's Advice page: a team note, Fix rounding in invoice or proration amounts, learned from 4 people and 16 runs, with when to use it, two steps, a pitfall, and its activity" width="820"></p>

**Every session as a trace.** Each session with how it went, the advice it was handed and whether that helped, and
every tool call it made.

<p align="center"><img src="docs/assets/readme/traces.png" alt="The Studio's Traces page: the session Run the billing test suite opened, rated went well, handed the note Run a service's test suite which helped, with its two tool calls" width="820"></p>

**Skills that improve from how they're used.** A skill's versions, how the sessions that loaded it went, and the
revision the memory proposes from the ones that failed.

<p align="center"><img src="docs/assets/readme/skill-evolution.png" alt="The Studio's Skills page: the skill billing-release-check with 2 versions, 5 sessions of which 2 succeeded and 3 failed, and a proposed revision that starts the database before the tests" width="820"></p>

## Why AmpUp Memory

|  | `CLAUDE.md` and rules files | RAG over your docs | Fact memory (Mem0, Zep) | AmpUp Memory |
|---|---|---|---|---|
| Learns from prior outcomes | Only when you edit it | No | Not its focus | Learns advice from how past runs went |
| Answers cite their source | No | The passages found | Varies | Every fact quotes its source |
| Who can read what | Anyone with the repo | Per index | Per user or app | Per fact: only people who can read all its sources |
| Where it lives | Your repo | Your vector store | Their cloud, or self-hosted | Iceberg tables in your bucket, or your laptop |

Choose it when you want agents to get better at repeated work, answers that cite their source, or memory that stays in
your own storage. The scores beside other memories are in [how it compares](#how-it-compares).

## Add memory to an app

Memory for each user of a chat app or agent, saved across sessions:

```bash
pip install "ampup-memory[local]"
```

```python
from ampup_memory import Memory

memory = Memory()  # kept in ./.ampup-memory
alice = memory.for_user("alice@example.com")  # or your own id: f"{user_id}@users.local"

alice.add("Alice wants her reports in euros.")
print([hit["text"] for hit in alice.search("reports")])  # ['Alice wants her reports in euros.']
print(memory.for_user("bob@example.com").search("reports"))  # []: Bob never sees Alice's
```

What a user adds is theirs alone; what you add with `memory.add(...)` is found for everyone. To use it in an agent,
search before the model call and put what comes back in the prompt, then add what's worth keeping.

It needs no framework or adapter. In a custom LlamaIndex `Workflow`, for example, beside the `ChatMemoryBuffer` that
holds the current chat:

```python
from ampup_memory import AsyncMemory
from llama_index.core.llms import ChatMessage
from llama_index.core.memory import ChatMemoryBuffer
from llama_index.core.workflow import StartEvent, StopEvent, Workflow, step

memory = AsyncMemory()  # Memory with every call awaited


class ChatWorkflow(Workflow):
    @step
    async def answer(self, ev: StartEvent) -> StopEvent:
        user = memory.for_user(ev.user)
        known = await user.search(ev.message, 5)  # from this user's earlier chats
        ev.chat.put(ChatMessage(role="user", content=ev.message))
        system = "What you know about this user:\n" + "\n".join(hit["text"] for hit in known)
        reply = await llm.achat([ChatMessage(role="system", content=system), *ev.chat.get()])
        ev.chat.put(reply.message)
        await user.add(ev.message)
        return StopEvent(result=reply.message.content)


chat = ChatMemoryBuffer.from_defaults(token_limit=8000)  # one per conversation
await ChatWorkflow().run(user="alice@example.com", message="...", chat=chat)  # llm: any LlamaIndex LLM
```

**What it needs.** macOS, or Linux with glibc 2.39+. `Memory()` runs the engine for you as a child process; the first
use downloads it once (70 to 90 MB), and after that nothing leaves the machine. With no model it ranks by keyword, so a
paraphrase that shares no words with the note isn't found, and it learns no advice. For search by meaning and advice,
[connect to a server](#use-it-from-code), local or hosted
([more on `Memory()`](clients/sdk/python/README.md#run-it-in-process)).

**Agent frameworks.** An adapter recalls before the agent answers, gives it `search_memory` and `remember_memory`
tools, and keeps the session, in async code too:

- **Python:** [LlamaIndex](clients/sdk/python/README.md#llamaindex) (`llama-index-core` 0.12.35 or newer, and
  [a custom `Workflow`](clients/sdk/python/README.md#a-custom-workflow)),
  [LangGraph](clients/sdk/python/README.md#langgraph), [LangChain](clients/sdk/python/README.md#langchain-retriever-and-tools),
  [OpenAI Agents SDK](clients/sdk/python/README.md#openai-agents-sdk),
  [Claude Agent SDK](clients/sdk/python/README.md#claude-agent-sdk), [Google ADK](clients/sdk/python/README.md#google-adk),
  [CrewAI](clients/sdk/python/README.md#crewai), [Pydantic AI](clients/sdk/python/README.md#pydantic-ai), and
  [more](clients/sdk/python/README.md#agent-frameworks).
- **TypeScript:** [Vercel AI SDK, Mastra, OpenAI Agents SDK and Claude Agent SDK](clients/sdk/typescript/README.md#agent-frameworks).

## Quickstart for coding agents

### 1. Install

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
```

This puts `ampup-memory` (the server and CLI) and `ampup-memory-client` (the agent side) in `~/.local/bin`. It runs
on macOS 13.4 or newer (Apple Silicon or Intel) and on Linux with glibc 2.39 or newer (Ubuntu 24.04, Debian 13, or
newer); on an older Linux, run the [Docker image](#other-ways-to-install). Other ways to install, including Windows,
are [below](#other-ways-to-install).

### 2. Index your Claude Code sessions and open the UI

If you use Claude Code, the last 30 days of your sessions are already on your laptop. Three commands turn them into
a memory you can open in your browser:

```bash
# Start the memory on this machine. AMPUP_MEMORY_LLM=claude runs its model calls through the
# Claude Code you're signed in to, so there's no API key to set.
# With no AMPUP_MEMORY_LLM, provider key or saved choice, the model is off and nothing is extracted;
# a first run at a terminal asks which to use.
AMPUP_MEMORY_LLM=claude ampup-memory serve --local --background   # data in ~/.ampup-memory

# Index your Claude Code sessions (~/.claude/projects, the last 30 days)
ampup-memory-client index --estimate   # how many sessions and tokens it would take; changes nothing
ampup-memory-client index --open       # say what goes where, ask, send them, and open Memory Replay in your browser

# Open the UI
ampup-memory studio                    # opens http://127.0.0.1:8080/studio/
```

**The UI is the Studio, at <http://127.0.0.1:8080/studio/>.** The local server serves it, so there's nothing else to
install or sign in to.

`index --open` opens **Memory Replay**: the lookups your sessions repeated, the tokens that wasted, and advice drawn
from your corrections.

In the Studio:

- **Facts**: what the memory holds as facts, grouped by what each fact is about.
- **Search → Look up**: ask about your code or decisions and get the facts an agent would, each linked to its session.
- **Traces**: every session, with the advice it was given.

<p align="center"><img src="docs/assets/readme/studio-facts.png" alt="The Studio's Facts page: the billing deploy entity with two facts, each quoting the note it came from" width="760"><br><sub>The Studio's Facts page, from sample data</sub></p>

Search works as soon as the sessions are in. A model reads them into facts only where you turn that on (start the
server with `AMPUP_MEMORY_EXTRACT_GOAL_BLIND=1`): the first then appear within minutes. **Advice** comes last, as the
memory learns from prior outcomes.

The memory is stored on your machine, in `~/.ampup-memory`. Secret-looking strings are redacted before a session is
sent to it, and its model calls go through your own Claude Code.

### 3. Keep it learning: Claude Code, Codex and other agents

Hooks make every new session ask for advice at its start and teach the memory at its end. With the server from step 2
running, set up each agent you use, in a terminal:

```bash
# Claude Code: the plugin (or, inside it: /plugin marketplace add ..., then /plugin install ...)
claude plugin marketplace add A79-ai/ampup-memory
claude plugin install ampup-memory@ampup-memory

# Codex: the hooks, the MCP server and the rules. Then restart Codex, run /hooks and trust them: it skips them until you do
ampup-memory-client hooks install --harness codex    # or cursor, gemini, copilot, ...

# Check: the server it found, and how the last hook went
ampup-memory-client doctor
```

`codex mcp add` or `claude mcp add` alone adds the tools only: nothing records your sessions or hands the agent advice
at its start. Both agents use the local server on port 8080, unless you signed this machine in to a hosted or
team server (`ampup-memory-client join`): then they use that one. More: [Codex](https://docs.ampup.ai/ampup-memory/codex),
[every agent](https://docs.ampup.ai/ampup-memory/coding-agents).

In the Claude desktop app, `/plugin` opens its plugin settings instead: there, **Add** → **Add marketplace**, paste
`https://github.com/A79-ai/ampup-memory`, and install **AmpUp Memory**. With the plugin, `/ampup-memory:index` runs the
index step for you.

Cursor or VS Code: one click adds the running server's MCP tools, without the hooks
([for the hosted server, and the hooks](https://docs.ampup.ai/ampup-memory/coding-agents#cursor-and-vs-code-in-one-click)).

[![Add to Cursor](https://cursor.com/deeplink/mcp-install-dark.svg)](https://cursor.com/en/install-mcp?name=ampup-memory&config=eyJ1cmwiOiJodHRwOi8vMTI3LjAuMC4xOjgwODAvbWNwIn0%3D)
[![Add to VS Code](https://img.shields.io/badge/VS_Code-Add_AmpUp_Memory-0098FF?logo=visualstudiocode&logoColor=white)](https://vscode.dev/redirect/mcp/install?name=ampup-memory&config=%7B%22type%22%3A%22http%22%2C%22url%22%3A%22http%3A%2F%2F127.0.0.1%3A8080%2Fmcp%22%7D)

The agents don't start the server. To keep it running with no terminal open, install it as a background service (a
LaunchAgent on macOS, a systemd user unit on Linux):

```bash
AMPUP_MEMORY_LLM=claude ampup-memory service install   # starts now, at login, and whenever it stops
ampup-memory service status                            # also: logs, restart, uninstall (your data stays)
```

Prefer not to run anything? [Hosted AmpUp Memory](https://memory.ampup.ai/?utm_source=github&utm_medium=readme) needs
only the plugin, and its Starter plan is free for 30 days
([hosted quickstart](https://docs.ampup.ai/ampup-memory/quickstart#hosted)).

### Other ways to install

<details>
<summary>PyPI, Windows, the Python and TypeScript clients, and building from source</summary>

**PyPI.** The same server and client, as [`ampup-memory-cli`](https://pypi.org/project/ampup-memory-cli/):

```bash
uv tool install ampup-memory-cli     # or: pipx install ampup-memory-cli
ampup-memory install                 # download the server now (70 to 90 MB, once)
```

The server is larger than PyPI allows, so `ampup-memory install` downloads it from the matching GitHub release into
`~/.ampup-memory/bin/` and checks it against the sha256 the package was built with. Skip it and the first
`serve --local` does the same, answering on its port only once the download is done.

**Windows.** Releases include the client for Windows, and the Claude Code plugin downloads it for you. Run the
server under WSL 2 (Ubuntu 24.04 or newer) or use the hosted memory.

**Just the client.** `AMPUP_MEMORY_INSTALL=client` makes the installer fetch only `ampup-memory-client`. On Linux
that needs glibc 2.28 or newer.

**Docker**, for Linux without glibc 2.39 (Ubuntu 22.04, Debian 12, RHEL 9, ...). Each server release is also
`ghcr.io/a79-ai/ampup-memory` (linux/amd64 and linux/arm64), the same server with the embedding model inside, so it
downloads nothing to run:

```bash
docker run -d --name ampup-memory --restart unless-stopped --network host \
  -v ampup-memory:/data ghcr.io/a79-ai/ampup-memory   # serve --local /data, http://127.0.0.1:8080
```

It runs `serve --local /data`: the memory lives in the `ampup-memory` volume, and like every local server it answers
only on 127.0.0.1 with no sign-in, which is why it shares the host's network (`-p` can't reach it). For it to learn
advice (and facts, with extraction on), give it a model: an Ollama on the host with `-e AMPUP_MEMORY_LLM=ollama`, or `-e
OPENROUTER_API_KEY=...` (add `-e AMPUP_MEMORY_EMBED=local` to keep embedding with the model inside)
([models](docs/guide/configuration.md#models)). `serve --local /data org 8090` after the image name serves on another
port. A release's tag pins it (`ghcr.io/a79-ai/ampup-memory:v<version>`); `:latest` is the newest release.
A team's server on a catalog, with sign-in, runs from the same image as `serve org 8080` with `-p 8080:8080 -e
AMPUP_MEMORY_SERVE_BIND=0.0.0.0` and its catalog's settings ([self-hosting](docs/guide/self-hosting.md)).

**What's downloaded later.** The installed server is a slim build. On first use it fetches only what a machine needs,
each file checked against its sha256 and kept under `~/.ampup-memory`: ONNX Runtime for local embeddings (search
ranks by keyword until then), and the cloud build when a command needs cloud storage (`AMPUP_MEMORY_PLATFORM` set to
gcp, snowflake, databricks or rest, or a `gs://`, `s3://` or `abfss://` location).

**Python and TypeScript clients**, for calling the server from code:

```bash
pip install ampup-memory        # Python 3.10+, clients/sdk/python
npm install ampup-memory        # Node 20+, clients/sdk/typescript
```

**From source.** You need `rustup` (the toolchain is pinned in `rust-toolchain.toml`), `protoc`, and Node.js for the
Studio. Build the Studio first, or the server serves a placeholder page instead of the UI:

```bash
npm --prefix clients/studio ci && npm --prefix clients/studio run build
cargo install --locked --path crates/memstore                          # ampup-memory
cargo install --locked --path crates/memstore-client --root ~/.local   # ampup-memory-client
```

**Upgrading from `memstore`.** The command was called `memstore` before the rename. The installer leaves `memstore`
as a link to `ampup-memory`.

</details>

## Use it from code

Start the server with a model. Without one it still stores and searches, but gives no advice: `/advice` returns 503,
and `get_advice` isn't offered over MCP.

```bash
# The model calls run through the Claude Code you're signed in to. Or, with a key: OPENROUTER_API_KEY=... in its place.
# AMPUP_MEMORY_COMPILE_SOURCES names what gets compiled into procedures (here, your notes); by default nothing does.
AMPUP_MEMORY_LLM=claude AMPUP_MEMORY_COMPILE_SOURCES=mcp:remember_memory: ampup-memory serve --local
```

It serves on http://127.0.0.1:8080, the Studio at `/studio/`. `curl -s localhost:8080/ready` returns
`{"ready":true,...}` once the server is ready for requests.

`--local` needs no Docker, catalog service or sign-in, and listens only on 127.0.0.1. Anthropic, OpenAI, Gemini,
Codex, Bedrock, Vertex AI, any OpenAI-compatible endpoint and Ollama also work
([models](https://docs.ampup.ai/ampup-memory/configuration#models)).

Remember a note, and the memory compiles it into a procedure in a minute or two (until then the advice is null). Then
a session asks for advice and is rewarded at the end:

```bash
curl -s localhost:8080/remember -d '{"source": "note:deploy", "body": "Deploy billing with ./deploy.sh billing. Never from a laptop on Fridays."}'
curl -s localhost:8080/query -d '{"data": [[0, {"find": "passages", "text": "deploy billing"}]]}'

curl -s localhost:8080/sessions -d '{"context": "deploy the billing service"}'               # -> session_id
curl -s localhost:8080/advice -d '{"session_id": "<id>", "question": "deploy the billing service"}'
curl -s localhost:8080/sessions/end -d '{"session_id": "<id>", "transcript": "…", "outcome": "deployed", "reward": 1}'
```

What `/advice` returned for that one note (trimmed; `…` marks what was cut):

```markdown
## Procedure: Deploy the billing service
**Use when:** You need to deploy the billing service.
1. **check-not-on-laptop-on-friday**: Before running the deploy on a Friday, check that you are not on a laptop. Billing must never be deployed from a laptop on Fridays. …
2. **do-not-deploy-from-laptop-on-friday**: Edge case: if it is Friday and the only machine available is a laptop, do not deploy billing from it. …
3. **deploy-billing**: Deploy billing by running `./deploy.sh billing`. …
**Sources:** mcp:remember_memory:service caller:note:deploy
```

That procedure comes from your notes. Rewarded runs teach the memory more: what worked, and the pitfalls of what
didn't. The [quickstart](https://docs.ampup.ai/ampup-memory/quickstart) walks through both, and
[the HTTP API](https://docs.ampup.ai/ampup-memory/http-api) lists every route. The same from Python:

```python
from ampup_memory import AmpUpMemory

mem = AmpUpMemory("http://127.0.0.1:8080", None)  # a local server; from_profile() uses `ampup-memory-client join`'s sign-in
mem.remember("note:deploy", "Deploy billing with ./deploy.sh billing.")
print(mem.query({"find": "passages", "text": "deploy billing"})["results"])

run = mem.session("deploy the billing service")  # the learning loop: advice per task, rewarded at the end
print(run.advice()["advice"])  # the procedure above
run.end("deployed", reward=1)
```

To give an agent this server's tools by hand, run
`claude mcp add --transport http ampup-memory http://localhost:8080/mcp` or
`codex mcp add ampup-memory --url http://localhost:8080/mcp`. That adds the tools only;
[step 3](#3-keep-it-learning-claude-code-codex-and-other-agents) sets up the hooks too.

### Offline

No key and no network: local embeddings (the default) and a local model through [Ollama](https://ollama.com).

```bash
ollama pull qwen2.5:3b                 # the default local model
ampup-memory embed warmup              # download the embedding model (~130 MB) while you're online
AMPUP_MEMORY_LLM=ollama AMPUP_MEMORY_CLIENT_UPDATE=off ampup-memory serve --local
```

`AMPUP_MEMORY_LLM_MODEL` picks another model, and `AMPUP_MEMORY_LLM_URL` another server (LM Studio, llama.cpp,
vLLM). If you start `serve --local` in a terminal with nothing configured, it asks once whether to use a key, Ollama,
or no model. More in the [quickstart](https://docs.ampup.ai/ampup-memory/quickstart#offline-on-your-laptop).

## Connect your work

`serve --local` reads these sources with credentials already on your machine. Nothing goes through AmpUp.

| Source | Add it | Credentials | What it reads |
|---|---|---|---|
| Local git history | `ampup-memory sources add git ~/code/my-repo` | None; no network | Commits: message, author, files touched |
| GitHub issues and PRs | `ampup-memory sources add github OWNER/REPO` | `GITHUB_TOKEN`, `GH_TOKEN` or `gh auth token`; none for a public repo | Issues and pull requests |
| Merged pull requests | `ampup-memory sources add github-prs OWNER/REPO` | A GitHub token, even for a public repo | Description, files, reviews and review threads; bots left out |
| GitLab issues and MRs | `ampup-memory sources add gitlab GROUP/PROJECT` | `GITLAB_TOKEN`; none for a public project | Issues and merge requests |
| A repository's skills | `ampup-memory sources add skills OWNER/REPO` | As for GitHub issues and PRs | Every `SKILL.md` on the default branch |
| A Linear team | `ampup-memory sources add linear acme/ENG` | `LINEAR_API_KEY` in the server's environment | Issues, comments and linked PRs |
| A Sentry project | `ampup-memory sources add sentry ORG/PROJECT` | `SENTRY_AUTH_TOKEN` or `sentry-cli login` | Issues: error, stack and activity |
| A Slack channel | `ampup-memory sources add slack general` | `SLACK_BOT_TOKEN` from the [read-only app manifest](https://docs.ampup.ai/ampup-memory/self-hosting) | Messages and thread replies |

Each source reads 30 days back by default (`--since 2026-01-01` for more), and the server rereads it every 10
minutes. `ampup-memory sources list` shows what was read and any errors. `sources remove` stops reading and keeps
what was read. The server never saves your tokens. The background service doesn't keep keys, so run `serve --local`
yourself to read Linear.

## How it compares

Gains over the same baseline, each measured in one session beside that baseline.

<!-- generated:begin compare -->
| Benchmark | AmpUp Memory | Mem0 Platform | OpenViking, learning from the same runs |
|---|---|---|---|
| [ORCA-bench](benchmarks/README.md#orca-bench), vs no memory | **+28.9 [+20.4, +37.5]** | —¹ | +4.7 [0.0, +10.4] \* |
| [DolphinBench](benchmarks/README.md#dolphinbench), vs reading the files, in each arm's own session; AmpUp's search tuned on the same requests (held out: +25.4) | **+35.0 [+29.8, +40.2]** | +22.4 [+17.1, +27.6] | +5.3 [−0.2, +10.8] \* |
| [CRMArena-Pro](benchmarks/README.md#crmarena-pro), vs SQL only | **+19.1 [+14.5, +23.9]** | —¹ | —¹ |
| [ALFWorld](benchmarks/README.md#alfworld), vs no memory | **+18.7 [+9.5, +28.5]** | —¹ | —¹ |
| [SWE-ContextBench](benchmarks/README.md#swe-contextbench), vs no memory | **+3.0 [+0.2, +5.8]** | — | +1.6 [−1.2, +4.6] \* |
| [τ²-bench banking](benchmarks/README.md#tau2-bench-banking), vs every policy as files | +3.1 [−3.4, +10.0] \* | — | −6.2 [−12.4, 0.0] \* |

\* Within noise: the 95% interval includes zero.<br>
¹ Runs that didn't run in the same session as their baseline are left out here so every number is a like-for-like pair; [benchmarks](benchmarks/README.md) reports them all.
<!-- generated:end compare -->

On recall benchmarks, run on Mem0's own harness with Claude Opus 5.5 answering and judging, AmpUp Memory scores 94.2%
on a 120-question LongMemEval-S sample and 97.1% on LoCoMo. That is within 2.5 points of Mem0 (95.8% and 97.5%) and of
putting the whole conversation in the prompt (96.7% and 97.8%). The trade-off is cost: in a separate 399-question
LongMemEval-S run, answering from AmpUp Memory cut answering API costs by about 95% against the whole history. Those
benchmarks ask whether a fact can be found again. AmpUp Memory is built to learn from outcomes, which they don't
measure ([memory recall](benchmarks/README.md#memory-recall-locomo-and-longmemeval)).

## Docs

The docs are at **[docs.ampup.ai](https://docs.ampup.ai/ampup-memory/overview)**, and the same guides are in
[docs/guide](docs/guide).

- [Quickstart](https://docs.ampup.ai/ampup-memory/quickstart) and [concepts](https://docs.ampup.ai/ampup-memory/concepts):
  episodes, facts, sessions, advice, rewards.
- [Advice](https://docs.ampup.ai/ampup-memory/advice): how advice is learned, judged and gated.
- [MCP](https://docs.ampup.ai/ampup-memory/mcp), [HTTP API](https://docs.ampup.ai/ampup-memory/http-api),
  [CLI](https://docs.ampup.ai/ampup-memory/cli).
- [Schemas and queries](https://docs.ampup.ai/ampup-memory/schemas-and-queries): typed memory, extraction, search
  ranking.
- [Self-hosting](https://docs.ampup.ai/ampup-memory/self-hosting): Iceberg REST (Polaris), BigLake, Snowflake,
  Databricks; GCS, S3, Azure.
- [Configuration](https://docs.ampup.ai/ampup-memory/configuration) and
  [security model](https://docs.ampup.ai/ampup-memory/security-model).
- [Benchmarks](benchmarks/README.md): how each benchmark was run and scored, with its results.

## Contribute

See [CONTRIBUTING.md](.github/CONTRIBUTING.md); contributions need the [CLA](.github/CLA.md). To build, you need the toolchain in
[Other ways to install](#other-ways-to-install), from source. Then:

```bash
cargo test --features dylib    # runs on a local in-memory catalog, with servers inside the test process
```

## Security

Report a vulnerability privately, as the [security policy](.github/SECURITY.md) says, never in a public issue.
[CodeQL](.github/workflows/codeql.yml) scans the code as `main` changes and weekly, and Dependabot watches the
dependencies. AmpUp's compliance status and documents are in its [trust center](https://www.ampup.ai/trust).

## Star history

<a href="https://star-history.com/#A79-ai/ampup-memory&Date"><img src="https://api.star-history.com/svg?repos=A79-ai/ampup-memory&type=Date" alt="Star history of A79-ai/ampup-memory" width="600"></a>

## License

Apache-2.0. See [LICENSE](LICENSE).
