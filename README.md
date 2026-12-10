<p align="center"><img src="assets/logo.svg" alt="AmpUp Memory logo" width="96" height="96"></p>

# AmpUp Memory: Learn from Agent Trajectories

[![CI](https://github.com/A79-ai/ampup-memory/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/A79-ai/ampup-memory/actions/workflows/ci.yml?query=branch%3Amain)
[![License: Apache-2.0](https://img.shields.io/github/license/A79-ai/ampup-memory)](LICENSE)
[![Release](https://img.shields.io/github/v/release/A79-ai/ampup-memory?filter=v0.2.*&label=release&color=brightgreen)](https://github.com/A79-ai/ampup-memory/releases)
[![PyPI](https://img.shields.io/pypi/v/ampup-memory?label=PyPI%20ampup-memory&color=brightgreen)](https://pypi.org/project/ampup-memory/)
[![npm](https://img.shields.io/npm/v/ampup-memory?label=npm%20ampup-memory&color=brightgreen)](https://www.npmjs.com/package/ampup-memory)

The memory for agents that gets better with use: it learns advice from the runs that went well and serves it
before the next one.

**[Docs](https://docs.ampup.ai/ampup-memory/overview)** · **[Website](https://www.ampup.ai/ampup-memory)** ·
[Quickstart](https://docs.ampup.ai/ampup-memory/quickstart) · [Benchmarks](benchmarks/README.md)

<!-- generated:begin chart -->
<p align="center">
  <img alt="Accuracy without and with AmpUp Memory on seven public benchmarks. DolphinBench 45.9% to 80.9% (+35.0; its search fixes were found on these test requests, and held out the gain is +25.4). ORCA-bench 6.3% to 35.2% (+28.9). CRMArena-Pro 57.6% to 76.7% (+19.1). ALFWorld (Haiku through the OpenRouter API, not claude -p) 79.1% to 97.8% (+18.7). SWE-ContextBench 27.6% to 30.6% (+3.0). τ²-bench banking 27.8% to 30.9% (+3.1, within noise). LongMemEval-S (399 questions, facts vs the whole history, GPT-5.6 Luna answering) 77.7% to 78.7% (+1.0, within noise, at about 1/20 of the whole history&#x27;s answering cost)." src="benchmarks/results.svg" width="860">
</p>
<!-- generated:end chart -->

- **ORCA-bench:** Claude Haiku 5.5 found 6.3% of incident root causes alone and 35.2% with notes learned from 454
  practice runs, +28.9 [+20.4, +37.5], at 26.3% lower cost per task.
- **CRMArena-Pro:** 57.6% of CRM questions answered right with SQL alone, 76.7% with learned notes,
  +19.1 [+14.5, +23.9].
- **DolphinBench:** 45.9% to 80.9%, +35.0, with search fixes found by reading failures on the same test requests.
  Held out, the gain is +25.4 [+19.7, +31.1].
- **Not a recall engine:** on recall benchmarks, which test finding a fact again (LoCoMo and a 120-question
  LongMemEval-S sample, on Mem0's harness with Claude Opus 5.5 answering), it scores below the full conversation and
  below Mem0 ([why](benchmarks/README.md#memory-recall-locomo-and-longmemeval)). The chart's LongMemEval-S is another
  setup: 399 questions with GPT-5.6 Luna answering, where facts extracted under one goal tie the whole history at
  about 1/20 of its answering cost.

Every result, with its method, intervals, per-task scores and the harness that ran it, is in
[benchmarks](benchmarks/README.md).

## How it works

```mermaid
flowchart LR
    task([Agent starts a task]) -->|get_advice| advice[Advice for this kind of task]
    advice --> work[Agent does the work]
    work -->|"end_session: transcript, outcome"| judged{Judged or rewarded}
    judged -->|"runs that went well"| learned[Learned advice]
    learned --> advice
    sources[(Docs, chats, PRs, issues)] -->|extracted| facts[Facts that cite their source]
    facts -->|search_memory| work
```

- **Advice learned from outcomes.** Before each task, the agent asks for advice and gets one skill for that kind of
  task. Advice is learned from earlier runs that were rewarded. Until there are some, it's a procedure compiled from
  your documents.
- **Facts with sources and permissions.** Notes, documents and conversations become searchable passages and facts.
  Every fact quotes its source, and only people who can read all of its sources can see it.
- **Storage you own.** Everything is kept as Apache Iceberg tables, in a catalog and bucket you run, or on your
  laptop with `serve --local`.

## Why AmpUp Memory

|  | `CLAUDE.md` and rules files | RAG over your docs | Fact memory (Mem0, Zep) | AmpUp Memory |
|---|---|---|---|---|
| Gets better from how runs went | Only when you edit it | No | Not its focus | Learns advice from rewarded runs |
| Answers cite their source | No | The passages found | Varies | Every fact quotes its source |
| Who can read what | Anyone with the repo | Per index | Per user or app | Per fact: only people who can read all its sources |
| Where it lives | Your repo | Your vector store | Their cloud, or self-hosted | Iceberg tables in your bucket, or your laptop |

If you need to find a fact from a long chat again, fact memory does that better: see
[how it compares](#how-it-compares).

## Quickstart

### 1. Install

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
```

This puts `ampup-memory` (the server and CLI) and `ampup-memory-client` (the agent side) in `~/.local/bin`. It runs
on macOS 13.4 or newer (Apple Silicon or Intel) and on Linux with glibc 2.39 or newer (Ubuntu 24.04, Debian 13, or
newer). Other ways to install, including Windows, are [below](#other-ways-to-install).

### 2. Index your Claude Code sessions and open the UI

If you use Claude Code, the last 30 days of your sessions are already on your laptop. Three commands turn them into
a memory you can open in your browser:

```bash
# Start the memory on this machine. AMPUP_MEMORY_LLM=claude runs its model calls through the
# Claude Code you're signed in to, so there's no API key to set.
AMPUP_MEMORY_LLM=claude ampup-memory serve --local --background   # data in ~/.ampup-memory

# Index your Claude Code sessions (~/.claude/projects, the last 30 days)
ampup-memory-client index --estimate   # how many sessions and tokens it would take; changes nothing
ampup-memory-client index --open       # send them, and open Memory Replay in your browser

# Open the UI
ampup-memory studio                    # opens http://127.0.0.1:8080/studio/
```

**The UI is the Studio, at <http://127.0.0.1:8080/studio/>.** The local server serves it, so there's nothing else to
install or sign in to.

What to look at:

- **Memory Replay**, the page `index --open` opens: what your sessions kept going back for (the same files, lookups
  and errors) and what that cost in tokens, the connectors your agents read most, the fact tables that would fit
  them, and advice drawn from your own corrections.
- **Facts** in the Studio: what the memory now knows from your sessions, grouped by the tool, service, bug or decision
  each fact is about.
- **Search**, its **Look up** tab: ask about your own code or decisions. You get the facts an agent would get, each
  linked to the session it came from.
- **Traces**: every session it read, newest first, with the advice each one was given.
- **Skills**: the `.claude/skills` of the repositories your sessions ran in, and how often each is used.

Search works as soon as the sessions are in. Facts are extracted in the background: the first appear within minutes,
and a full month of sessions takes longer. **Advice** comes last, as the memory learns from how sessions went.

The memory is stored on your machine, in `~/.ampup-memory`. Secret-looking strings are redacted before a session is
sent to it, and its model calls go through your own Claude Code.

### 3. Keep it learning

Install the Claude Code plugin, and every new session asks for advice at its start and teaches the memory at its end:

```text
/plugin marketplace add A79-ai/ampup-memory
/plugin install ampup-memory@ampup-memory
```

In the Claude desktop app, `/plugin` opens its plugin settings instead: there, **Add** → **Add marketplace**, paste
`https://github.com/A79-ai/ampup-memory`, and install **AmpUp Memory**. With the plugin, `/ampup-memory:index` runs the
index step for you. The plugin starts the local server itself when nothing is running on port 8080
(`AMPUP_MEMORY_AUTOSTART=0` turns that off). Other agents: [coding agents](https://docs.ampup.ai/ampup-memory/coding-agents).

To keep the server running with no terminal open, install it as a background service (a LaunchAgent on macOS, a
systemd user unit on Linux):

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
```

The server is larger than PyPI allows, so the first run downloads it from the matching GitHub release into
`~/.ampup-memory/bin/` and checks it against the sha256 the package was built with.

**Windows.** Releases include the client for Windows, and the Claude Code plugin downloads it for you. Run the
server under WSL 2 (Ubuntu 24.04 or newer) or use the hosted memory.

**Just the client.** `AMPUP_MEMORY_INSTALL=client` makes the installer fetch only `ampup-memory-client`. On Linux
that needs glibc 2.28 or newer.

**What's downloaded later.** The installed server is a slim build. On first use it fetches only what a machine needs,
each file checked against its sha256 and kept under `~/.ampup-memory`: ONNX Runtime for local embeddings (search
ranks by keyword until then), and the cloud build when a command needs cloud storage (`AMPUP_MEMORY_PLATFORM` set to
gcp, snowflake, databricks or rest, or a `gs://`, `s3://` or `abfss://` location).

**Python and TypeScript clients**, for calling the server from code:

```bash
pip install ampup-memory        # Python 3.10+, sdk/python
npm install ampup-memory        # Node 20+, sdk/typescript
```

**From source.** You need `rustup` (the toolchain is pinned in `rust-toolchain.toml`), `protoc`, and Node.js for the
Studio. Build the Studio first, or the server serves a placeholder page instead of the UI:

```bash
npm --prefix studio ci && npm --prefix studio run build
cargo install --locked --path .                                        # ampup-memory
cargo install --locked --path crates/memstore-client --root ~/.local   # ampup-memory-client
```

**Upgrading from `memstore`.** The command was called `memstore` before the rename. The installer leaves `memstore`
as a link to `ampup-memory`.

</details>

## Use it from code

The server needs a model to extract facts, compile procedures and learn advice. Without one it still stores and
searches, but `get_advice` isn't offered over MCP and `/advice` returns 503.

```bash
AMPUP_MEMORY_LLM=claude ampup-memory serve --local    # http://127.0.0.1:8080; the Studio is at /studio/
# or with a key: OPENROUTER_API_KEY=... ampup-memory serve --local
claude mcp add --transport http ampup-memory http://localhost:8080/mcp
```

`--local` needs no Docker, catalog service or sign-in, and listens only on 127.0.0.1. Anthropic, OpenAI, Gemini,
Codex, Bedrock, Vertex AI, any OpenAI-compatible endpoint and Ollama also work
([models](https://docs.ampup.ai/ampup-memory/configuration#models)).

Remember something, search for it, and run a session that asks for advice and is rewarded at the end:

```bash
curl -s localhost:8080/remember -d '{"source": "note:deploy", "body": "Deploy billing with ./deploy.sh billing. Never from a laptop on Fridays."}'
curl -s localhost:8080/query -d '{"data": [[0, {"find": "passages", "text": "deploy billing"}]]}'

curl -s localhost:8080/sessions -d '{"context": "deploy the billing service"}'               # -> session_id
curl -s localhost:8080/advice -d '{"session_id": "<id>", "question": "deploy the billing service"}'
curl -s localhost:8080/sessions/end -d '{"session_id": "<id>", "transcript": "…", "outcome": "deployed", "reward": 1}'
```

A new memory has no advice until it has rewarded runs to learn from or documents to compile. The
[quickstart](https://docs.ampup.ai/ampup-memory/quickstart) walks through both, and
[the HTTP API](https://docs.ampup.ai/ampup-memory/http-api) lists every route. The same from Python:

```python
from ampup_memory import AmpUpMemory

mem = AmpUpMemory("http://127.0.0.1:8080", None)  # a local server; from_profile() uses `ampup-memory-client join`'s sign-in
mem.remember("note:deploy", "Deploy billing with ./deploy.sh billing.")
print(mem.query({"find": "passages", "text": "deploy billing"})["results"])

run = mem.session("deploy the billing service")  # the learning loop: advice per task, rewarded at the end
print(run.opening["advice"])
run.end("deployed", reward=1)
```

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
| A repository's skills | `ampup-memory sources add skills OWNER/REPO` | As for GitHub issues and PRs | Every `SKILL.md` on the default branch |
| A Linear team | `ampup-memory sources add linear acme/ENG` | `LINEAR_API_KEY` in the server's environment | Issues, comments and linked PRs |
| A Sentry project | `ampup-memory sources add sentry ORG/PROJECT` | `SENTRY_AUTH_TOKEN` or `sentry-cli login` | Issues: error, stack and activity |
| A Slack channel | `ampup-memory sources add slack general` | `SLACK_BOT_TOKEN` from the [read-only app manifest](https://docs.ampup.ai/ampup-memory/self-hosting) | Messages and thread replies |

Each source reads 30 days back by default (`--since 2026-01-01` for more), and the server rereads it every 10
minutes. `ampup-memory sources list` shows what was read and any errors. `sources remove` stops reading and keeps
what was read. The server never saves your tokens. The background service doesn't keep keys, so run `serve --local`
yourself to read Linear.

## How it compares

Gains over the same baseline, each measured in one session beside that baseline. Mem0 and OpenViking runs that
didn't run beside their baseline are left out here and shown, marked, on the [benchmarks](benchmarks/README.md) page.

<!-- generated:begin compare -->
| Benchmark | AmpUp Memory | Mem0 Platform | OpenViking, learning from the same runs |
|---|---|---|---|
| [ORCA-bench](benchmarks/README.md#orca-bench), vs no memory | **+28.9 [+20.4, +37.5]** | not beside its baseline | +4.7 [0.0, +10.4] \* |
| [DolphinBench](benchmarks/README.md#dolphinbench), vs reading the files, in each arm's own session; AmpUp held out | **+25.4 [+19.7, +31.1]** | +22.4 [+17.1, +27.6] | +5.3 [−0.2, +10.8] \* |
| [CRMArena-Pro](benchmarks/README.md#crmarena-pro), vs SQL only | **+19.1 [+14.5, +23.9]** | not beside its baseline | not beside its baseline |
| [SWE-ContextBench](benchmarks/README.md#swe-contextbench), vs no memory | **+3.0 [+0.2, +5.8]** | not run | +1.6 [−1.2, +4.6] \* |
| [τ²-bench banking](benchmarks/README.md#tau2-bench-banking), vs every policy as files | +3.1 [−3.4, +10.0] \* | not run | −6.2 [−12.4, 0.0] \* |
| [ALFWorld](benchmarks/README.md#alfworld), through `claude -p`, vs no memory at 91.8% | **+6.0 [+2.2, +10.4]** | not beside its baseline | −9.0 [−17.5, −1.5] |

\* Within noise: the 95% interval includes zero.

ALFWorld ran the same games two ways. Through the OpenRouter API, the chart's run, Haiku alone solves 79.1% and with AmpUp Memory 97.8%, +18.7. Through `claude -p` on a Claude Code subscription, the run in this table and the one where OpenViking ran beside its baseline, Haiku alone already solves 91.8% and with AmpUp Memory 97.8%, +6.0.
<!-- generated:end compare -->

On recall benchmarks, run on Mem0's own harness with Claude Opus 5.5 answering and judging, AmpUp Memory does not beat
the full conversation or Mem0: LoCoMo 97.1% against Mem0's 97.5% and the full conversation's 97.8%, and a 120-question
LongMemEval-S sample 89.2% against 95.8% and 96.7%, each arm in its own session. Those benchmarks ask whether a fact
can be found again. AmpUp Memory is built to learn from outcomes, which they don't measure. That sample is a different
setup from the chart's LongMemEval-S result: there, on 399 questions with GPT-5.6 Luna answering and GPT-4o judging,
the whole history scores 77.7% and facts extracted under one goal 78.7%, within noise of each other, at about 1/20 of
the whole history's answering cost.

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

See [CONTRIBUTING.md](CONTRIBUTING.md); contributions need the [CLA](CLA.md). To build, you need the toolchain in
[Other ways to install](#other-ways-to-install), from source. Then:

```bash
cargo test --features dylib    # runs on a local in-memory catalog, with servers inside the test process
```

## License

Apache-2.0. See [LICENSE](LICENSE).
