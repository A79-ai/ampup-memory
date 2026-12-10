<p align="center"><img src="assets/logo.svg" alt="AmpUp Memory logo" width="96" height="96"></p>

# AmpUp Memory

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

A conversation is a session. Each task in it asks for advice (`get_advice`) and gets one skill for that kind of
task: a note learned from earlier rewarded runs, or, before any exist, a procedure compiled from your documents.
When the session ends, its transcript and outcome are judged or rewarded, and a rewarded session teaches the next
one. Underneath is a cited memory: notes, documents and conversations become searchable passages and facts, each
fact quoting its source and visible only to people who may read every source it cites. Everything is stored as
Apache Iceberg tables in a catalog and bucket you run.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
```

That puts `ampup-memory` (server and CLI) and `ampup-memory-client` (hooks for coding agents) in `~/.local/bin`, from
the newest [release](https://github.com/A79-ai/ampup-memory/releases), for macOS on Apple Silicon (13.4 or newer;
Intel Macs get a build again from the next release) or Linux on arm64/x86_64 (glibc 2.39 or newer). It needs only `curl` (or `wget`) and `tar`.
`AMPUP_MEMORY_INSTALL=client` installs the client alone (on Linux it needs only glibc 2.28 or newer). The command was
`memstore` before the rename; the installer leaves `memstore` as a link to it.

Or from PyPI, as [`ampup-memory-cli`](https://pypi.org/project/ampup-memory-cli/) (the same platforms):

```bash
uv tool install ampup-memory-cli     # or: pipx install ampup-memory-cli
ampup-memory serve --local
```

The server is too big for PyPI's 100 MiB file limit, so on its first run `ampup-memory` downloads it from the
matching GitHub release (once, into `~/.ampup-memory/bin/`) and refuses it unless it matches the sha256 the package
was built with.

Either way the server is the release's slim build, which serves a local store (`ampup-memory serve --local`)
whole. What only some machines need is downloaded on first use, each checked against its sha256 and kept under
`~/.ampup-memory`: ONNX Runtime, on the first embedding with the local model (searches rank by keyword until then),
and, for a command that needs cloud storage (`AMPUP_MEMORY_PLATFORM` gcp, snowflake, databricks or rest, or a gs://,
s3:// or abfss:// location), the same release's cloud build, which it then runs in its place.

AmpUp also runs it for you: [hosted AmpUp Memory](https://memory.ampup.ai/?utm_source=github&utm_medium=readme) needs
no install beyond the plugin, and its Starter plan is free for 30 days
([hosted quickstart](https://docs.ampup.ai/ampup-memory/quickstart#hosted)).

For Claude Code, add this repository as a plugin marketplace and install the plugin; it downloads its client from the
releases if none is installed ([coding agents](https://docs.ampup.ai/ampup-memory/coding-agents)):

```text
/plugin marketplace add A79-ai/ampup-memory
/plugin install ampup-memory@ampup-memory
```

In the Claude desktop app, `/plugin` opens its plugin settings instead: there, **Add** → **Add marketplace**, paste
`https://github.com/A79-ai/ampup-memory`, and install **AmpUp Memory** from the list. With no team server named, a
session's start runs the local server (`ampup-memory serve --local --background`) when nothing answers on port 8080
(`AMPUP_MEMORY_AUTOSTART=0` turns this off), and the first start saves the model Claude Code's environment names in
`~/.ampup-memory/llm.json`.

From code, the Python and TypeScript clients wrap the server's routes:

```bash
pip install ampup-memory        # Python 3.10+, sdk/python
npm install ampup-memory       # Node 20+, sdk/typescript
```

To build from source instead, you need `rustup` (the toolchain is pinned in `rust-toolchain.toml`) and `protoc`:

```bash
cargo install --locked --path .                                        # ampup-memory: server and CLI
cargo install --locked --path crates/memstore-client --root ~/.local   # ampup-memory-client: hooks for coding agents
```

## Quickstart

Start a local server with a model, so it can extract facts, compile procedures and learn advice. With
`AMPUP_MEMORY_LLM=claude` each model call runs the Claude Code you are already signed in to, with no key:

```bash
AMPUP_MEMORY_LLM=claude ampup-memory serve --local    # ~/.ampup-memory, http://127.0.0.1:8080
# or: OPENROUTER_API_KEY=... ampup-memory serve --local
claude mcp add --transport http ampup-memory http://localhost:8080/mcp
```

`--local` needs no Docker, catalog service or sign-in, and binds to 127.0.0.1. Anthropic, OpenAI, Gemini, Codex,
Bedrock, Vertex AI, any OpenAI-compatible endpoint or a local Ollama work too ([models](https://docs.ampup.ai/ampup-memory/configuration#models)).
**With no model, the server stores and searches but extracts, compiles and learns nothing:** `get_advice` isn't
offered over MCP and `/advice` answers 503.

Then remember, search, and run a session that asks for advice and is rewarded at the end:

```bash
curl -s localhost:8080/remember -d '{"source": "note:deploy", "body": "Deploy billing with ./deploy.sh billing. Never from a laptop on Fridays."}'
curl -s localhost:8080/query -d '{"data": [[0, {"find": "passages", "text": "deploy billing"}]]}'

curl -s localhost:8080/sessions -d '{"context": "deploy the billing service"}'               # -> session_id
curl -s localhost:8080/advice -d '{"session_id": "<id>", "question": "deploy the billing service"}'
curl -s localhost:8080/sessions/end -d '{"session_id": "<id>", "transcript": "…", "outcome": "deployed", "reward": 1}'
```

A new memory has no advice to give until it has rewarded runs to learn from or documents to compile; the
[quickstart](https://docs.ampup.ai/ampup-memory/quickstart) walks through both. HTTP routes: `/remember`, `/search`,
`/query`, `/advice`, `/sessions`, `/sessions/end`, `/runs`, `/runs/reward`, and `/mcp`
([all routes](https://docs.ampup.ai/ampup-memory/http-api)). The same from Python:

```python
from ampup_memory import AmpUpMemory

mem = AmpUpMemory("http://127.0.0.1:8080", None)  # a local server; from_profile() uses `ampup-memory-client join`'s sign-in
mem.remember("note:deploy", "Deploy billing with ./deploy.sh billing.")
print(mem.query({"find": "passages", "text": "deploy billing"})["results"])

run = mem.session("deploy the billing service")  # the learning loop: advice per task, rewarded at the end
print(run.opening["advice"])
run.end("deployed", reward=1)
```

To keep it always on, with no terminal open, install it as a background service (a LaunchAgent on macOS, a systemd
user unit on Linux). It keeps the model your shell names in `~/.ampup-memory/llm.json`, readable by you alone:

```bash
AMPUP_MEMORY_LLM=claude ampup-memory service install   # starts now, at login, and again if it stops
ampup-memory service status                            # or: logs, restart, uninstall (the data stays)
```

### Offline, on your laptop

No key and no network: local embeddings (the default) and a local model through [Ollama](https://ollama.com).

```bash
ollama pull qwen2.5:3b                 # the default local model
ampup-memory embed warmup              # fetch the embedding model (~130 MB) while you're online
AMPUP_MEMORY_LLM=ollama AMPUP_MEMORY_CLIENT_UPDATE=off ampup-memory serve --local
```

`AMPUP_MEMORY_LLM_MODEL` picks another model, `AMPUP_MEMORY_LLM_URL` another server (LM Studio, llama.cpp, vLLM).
Started in a terminal with nothing configured, `serve --local` asks once whether to use a key, the local Ollama, or
no model. More in the [quickstart](https://docs.ampup.ai/ampup-memory/quickstart#offline-on-your-laptop).

### Sources it reads by itself

`serve --local` reads these with credentials you already hold, and nothing goes through anyone else:

| Source | Add it | It needs |
|---|---|---|
| GitHub issues and pull requests | `ampup-memory sources add github OWNER/REPO` | the token this machine holds: `GITHUB_TOKEN`, `GH_TOKEN`, else `gh auth token` |
| Merged pull requests, with reviews and diffs | `ampup-memory sources add github-prs OWNER/REPO` | a token, even for a public repository |
| Local git history | `ampup-memory sources add git ~/code/my-repo` | the `git` already installed; no network |
| A Linear team | `ampup-memory sources add linear acme/ENG` | `LINEAR_API_KEY` in the server's environment (never stored) |
| A Sentry project | `ampup-memory sources add sentry ORG/PROJECT` | `SENTRY_AUTH_TOKEN`, `AMPUP_MEMORY_SENTRY_TOKEN_FILE` or `sentry-cli login`; `SENTRY_URL` for a self-hosted or EU Sentry |
| A Slack channel | `ampup-memory sources add slack general` | `SLACK_BOT_TOKEN` of an app made from the read-only manifest in the [self-hosting guide](https://docs.ampup.ai/ampup-memory/self-hosting) |

Each reads 30 days back (`--since 2026-01-01` for more). `sources list` shows records read, last read and any error;
`sources remove` stops reading and keeps what was read. A running server picks a new source up within a minute and
reads each one every 10 minutes. The background service never writes keys into its file, so run `serve --local`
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

The docs live at **[docs.ampup.ai](https://docs.ampup.ai/ampup-memory/overview)**; the same guides are in
[docs/guide](docs/guide) here.

- [Quickstart](https://docs.ampup.ai/ampup-memory/quickstart) and [concepts](https://docs.ampup.ai/ampup-memory/concepts): episodes, facts, sessions,
  advice, rewards.
- [Advice](https://docs.ampup.ai/ampup-memory/advice): how notes are learned, judged and gated.
- [MCP](https://docs.ampup.ai/ampup-memory/mcp), [HTTP API](https://docs.ampup.ai/ampup-memory/http-api), [CLI](https://docs.ampup.ai/ampup-memory/cli).
- [Schemas and queries](https://docs.ampup.ai/ampup-memory/schemas-and-queries): typed memory, extraction, search ranking.
- [Self-hosting](https://docs.ampup.ai/ampup-memory/self-hosting): Iceberg REST (Polaris), BigLake, Snowflake, Databricks; GCS, S3,
  Azure.
- [Configuration](https://docs.ampup.ai/ampup-memory/configuration) and [security model](https://docs.ampup.ai/ampup-memory/security-model).
- [Benchmarks](benchmarks/README.md): how each published benchmark was run and scored, with its results.

## Develop

```bash
cargo test    # runs on a local in-memory catalog, servers inside the test process
```

## License

Apache-2.0. See [LICENSE](LICENSE).
