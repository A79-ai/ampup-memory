# ALFWorld

The code behind AmpUp Memory's published ALFWorld numbers: Claude Haiku 5.5 plays the 134 `valid_unseen` games of
[ALFWorld](https://github.com/alfworld/alfworld) (MIT licence; text environment at revision
`aaba6870f86c5be6a08a491f32a50b906227bc3e`, game files from its 0.2.2 and 0.4.2 releases), one attempt per game, up to
50 decisions, with a 3,500-character memory slot filled by each arm.

## Published numbers

| Arm | Folder | Solved (of 134) | Agent cost per game |
|---|---|---|---|
| No memory | `frozen-ampup/` | 106 (79.1%) | $0.00622 |
| Raw history retrieval | `frozen-ampup/` | 111 (82.8%) | $0.00803 |
| AmpUp Memory advice | `frozen-ampup/` | 131 (97.8%) | $0.00293 (routing excluded) |
| Mem0 Platform over the graded runs | `mem0-runs/` | 120 (89.6%) | $0.00633 |
| OpenViking over the graded runs | `openviking-runs/` | 116 (86.6%) | $0.0076 |

All five went through OpenRouter (`anthropic/claude-haiku-5.5`, medium reasoning effort, max 4,096 output tokens).
Against no memory: AmpUp **+18.7** points. Mem0 (+10.4) and OpenViking (+7.5) ran days after the no-memory arm, in
other sessions, so their differences are not like-for-like ([benchmarks page](../../README.md#alfworld)).

The frozen run's README gives **$4.92** for the whole run, including training, learning, two development rounds and
the final stage. The final stage alone cost $0.833 (no memory), $1.076 (raw history) and $0.413 (AmpUp). For Mem0 and
OpenViking only the agent calls were recorded. What ingesting the training attempts cost (Opus summaries, Mem0
Platform, OpenViking embeddings) was not recorded.

Two folders hold runs that are not published. `mem0-runs-claude-p/` is Mem0 on the `claude -p` transport (97.0%).
`openviking-learned/` is OpenViking's trainer on `claude -p` (82.8%). On `claude -p`, Haiku with no memory solved 91.8%
of the games, not 79.1%. The transports do not compare, so the published table uses OpenRouter only.

## Layout

- `shared/`: files every arm uses unchanged (agent prompt, environment worker, scheduler, OpenRouter logging proxy,
  pinned requirements, asset list, Dockerfile). `frozen-splits.json` holds the frozen game cohorts and protocol
  settings (see Changes).
- `frozen-ampup/`: the 2026-10-31 frozen run.
  - `train.py` collects 120 attempts on 60 training games.
  - `learn.py` loads the graded runs and learns advice.
  - `verify_memory.py` checks the learned memory.
  - `evaluation-v2/prepare.py` freezes the evaluation cohorts.
  - `evaluation-v2/run.py preflight|valid_seen|valid_unseen` runs the three arms.
  - `report.py` and `audit.py` summarise and check the results.
  - `budget_gateway.py` is the cost-capped OpenRouter gateway every model call went through.
- `openviking-runs/`, `mem0-runs/`: one arm each on the frozen protocol. A render script pre-ranks the memory each
  game gets into `<out>/advice/<arm>/`, then `run.py valid_unseen` plays the games and `run.py export` writes the rows.
- `openviking-learned/`, `mem0-runs-claude-p/`: the unpublished `claude -p` variants.
- `offline/alfworld_artifact.py`: packs a frozen run's output folder (`export`) and rebuilds the result rows and paper
  tables from it without model calls (`reproduce --check`).

`.manifest.tsv` maps each file to the source it came from and says what changed.

## Environment variables (names only)

| Variable | Used by | Meaning |
|---|---|---|
| `OPENROUTER_API_KEY` | gateway, `shared/or_proxy.py`, OpenViking render | OpenRouter key |
| `OPENROUTER_KEY_FILE` | `frozen-ampup/evaluation-v2/run.py` | optional env file to read the key from instead |
| `MEMSTORE_BIN` | `frozen-ampup/` | memory engine binary (default: `ampup-memory` on `PATH`) |
| `AMPUP_MEMORY_ADVICE_SRC` | `frozen-ampup/evaluation-v2/` | optional engine source file to pin as well |
| `MEM0_API_KEY` / `MEM0_KEY_FILE` | Mem0 render (`harness/common/evals/mem0_platform.py`) | Mem0 Platform key |
| `MEM0_USER_PREFIX` | same | prefix for Mem0 user ids (default `bench-mem0-`) |
| `ALFWORLD_OUT` | arm scripts | where advice, traces and rows go (default `<arm>/out`) |
| `ALFWORLD_FROZEN_DIR` | arm scripts | the frozen run's final `memstore.jsonl` and `traces.tar.gz` (default `offline/out/results/alfworld/2026-10-31-frozen`) |
| `ALFWORLD_CHECKED_DIR` | arm scripts | optional run folder whose preflight checked the image; unset skips that check |
| `ALFWORLD_TRAINING_RUNS` | `openviking-learned/ov_records.py` | `training-runs.jsonl` (default `frozen-ampup/`) |
| `ALFWORLD_ARTIFACT_ROOT`, `AMPUP_MEMORY_SRC` | `offline/alfworld_artifact.py` | output root and engine checkout |
| `CLAUDE_CODE_OAUTH_TOKEN` | `claude -p` variants (`evals.claude_shim`) | Claude Code subscription token |

## Running

These commands have not been run end to end from this tree.

1. Build the environment image (linux/amd64). It downloads the pinned ALFWorld assets and checks every evaluation
   game's sha256:

   ```
   docker build --platform linux/amd64 -t alfworld-eval:aaba687-py311 harness/alfworld/shared
   ```

2. Run the frozen arms against a local AmpUp Memory engine:

   ```
   cd harness/alfworld/frozen-ampup
   MEMSTORE_BIN=$(which ampup-memory) OPENROUTER_API_KEY=... python3 train.py
   python3 learn.py && python3 verify_memory.py
   python3 evaluation-v2/prepare.py
   python3 evaluation-v2/run.py preflight
   python3 evaluation-v2/run.py valid_seen
   python3 evaluation-v2/run.py valid_unseen
   ```

   `run.py` starts the gateway on port 18973 and serves the learned store on port 18974. The frozen engine's command
   was `<bin> --direct serve org 18974 --local <store>`, with its settings in `MEMSTORE_*` environment variables
   (`learn.py environment()`). Check that the `ampup-memory serve --local` you run accepts that command line and
   those settings.

   `train.py` expects a container named `memstore-alfworld-train-20261031` with `env_worker.py` and the training
   games under `/work`. The frozen run built that container by hand. One way to make it: start a container from the
   image above, extract the `assets.json` archives into `frozen-ampup/data/`, then copy `frozen-ampup/env_worker.py`
   and `data/` into the container with `docker cp`.

3. Run the comparison arms. They score against the frozen run's final rows and traces. Build those with
   `offline/alfworld_artifact.py export --source <frozen-ampup output>` and then `reproduce`, or point
   `ALFWORLD_FROZEN_DIR` at a folder that already holds `memstore.jsonl` and `traces.tar.gz`. The usage lines at the
   top of each arm's `run.py` and render script give the order: start `shared/or_proxy.py`, render the advice, run
   `valid_unseen`, then `export`. Mem0 needs a Mem0 Platform account (`MEM0_API_KEY`). OpenViking needs the
   `openviking` package that `harness/common/evals/builds/openviking.py` drives.

## What cannot be rerun publicly, and why

- **The frozen engine.** Two engine builds ran the frozen AmpUp arm:
  - Learning used an installed private release, `memstore v0.1.0-rc.11`.
  - Evaluation served a debug build of a private engine commit with uncommitted changes to its advice code (a dirty
    local overlay).

  Neither build is public. The public `ampup-memory` binary replaces both, so a rerun tests today's engine, not the
  exact bytes behind 97.8%.
- **The frozen evidence stays private.** The archives behind the published rows stay private: provider call logs,
  the frozen memory store, the evaluation manifest with private pins, and the rendered advice files. Without them:
  - `offline/alfworld_artifact.py reproduce --check` has nothing to check against.
  - The comparison arms need your own frozen-ampup run, not the published one.

  `export` also lists diagnostic files from the frozen run's folder that this tree does not ship (heating diagnosis,
  routing regression, calibration). On a fresh run that list needs trimming.
- **Mem0** runs on the hosted Mem0 Platform, so it needs your own account and its results can drift with the service.
- **The image.** The original container's base image was recorded only by a local id. `shared/Dockerfile` is the
  2026-11-02 rebuild, pinned by digest. Its image id differs from the published runs' image id, so the arms'
  image check runs only when `ALFWORLD_CHECKED_DIR` is set.

## Changes from the runs as published

- The published evaluation manifest (`manifest.json`, sha256 `7bc39fa3…`) also pinned private inputs, the engine
  binary and provider call ids. It is replaced by `shared/frozen-splits.json`: the same game cohorts (public paths and
  sha256) and protocol settings, which are the only parts the worker, `fetch_assets.py` and the arms read. The
  Dockerfile and the arms' pins use its new sha256 (`0d17d7c4…`). Every other pinned file (prompt, worker,
  scheduler) is byte-identical.
- Machine-specific paths are now environment variables or folders relative to this tree (see `.manifest.tsv`).
