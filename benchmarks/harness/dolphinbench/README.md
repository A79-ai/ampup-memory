# DolphinBench

The code that ran and graded AmpUp Memory's published DolphinBench results. The files keep the paths the published
runs used (`evals/adapters/dolphinbench/`, `evals/arms/dolphinbench/`, ...), so you lay them over `harness/common`:

```bash
harness/assemble.sh ~/ampup-bench dolphinbench                               # main-line arms
harness/assemble.sh ~/ampup-bench dolphinbench dolphinbench/branch-overlay   # + Mem0 / OpenViking arms, and new Claude Code runs
cd ~/ampup-bench
```

The second command also copies a spare `branch-overlay/` folder into the tree. Nothing reads it, so you can delete it.

`.manifest.tsv` lists each file with where it came from and what was changed. `main:` means the harness's main line.
`dolphinbench-branch:` means a branch that was never merged, and it holds the Mem0 and OpenViking arms.
`.common-requests.txt` lists what the branch changed in `common/` and how the overlay carries each change.

## Results this code produced

Agent: Claude Haiku 5.5 as Claude Code (`claude -p`, high effort) unless named otherwise. Scores come from DolphinBench's
own grader, run on the 480 held-out tests of the climb split (`evals/splits/dolphinbench/climb-test.txt`). Cost is the
agent's tokens priced at list price. The runs used a Claude Code subscription, so nothing was actually billed.

| Arm (spec) | Session | Accuracy | Scored | $/task |
|---|---|---|---|---|
| History as files (`files`) | climb-test-check + climb-test-rest | 47.0% | 457 | 0.0073 |
| AmpUp Memory search (`memstore`) | same | 57.9% | 480 | 0.0073 |
| Search + compiled procedures (`aip`) | same | **62.9%** | 480 | 0.0074 (+ routing, see below) |
| + round-4 learned notes (`climb-r4-test` on 90, `climb-r4-rest` on 390) | climb-test-check-r4 + climb-test-rest | **72.3%** | 480 | 0.0096 (+ routing) |
| Files (`files`) | main-test-480 | 45.9% | 460 | 0.0076 |
| Round-4 notes on the current search (`climb-r4-notes-test-main`) | main-test-480 | **81.3%** | 480 | 0.0075 |
| Sonnet 5.5, files | sonnet-test-480 | **81.4%** | 468 | 0.1187 |
| Sonnet 5.5, files | sonnet-climb-test-480 | 76.5% | 469 | 0.1173 |
| Sonnet 5.5, its own notes on the current search (`sonnet-climb-r4-notes-test-main`) | sonnet-climb-test-480 | 87.3% | 480 | 0.0886 |
| Opus 5.5, files | opus-test-480 | 90.8% | 455 | 0.2873 |
| *Branch:* files | mem0-runs-480 | 43.0% | 456 | 0.0069 |
| *Branch:* Mem0 Platform over the history + 180 graded runs (`mem0-runs`) | mem0-runs-480 | **65.4%** | 480 | 0.0055 |
| *Branch:* files | ov-runs-480 | 38.5% | 455 | 0.0062 |
| *Branch:* OpenViking over the history + the same runs (`openviking-runs`) | ov-runs-480 | 43.3% | 480 | 0.0070 |
| *Branch:* files | ov-search-480 | 42.0% | 455 | 0.0062 |
| *Branch:* OpenViking search over the history (`openviking`) | ov-search-480 | 46.5% | 480 | 0.0073 |

Paired differences, from a task bootstrap with 10,000 resamples and seed 0:

| Comparison | Difference [95% CI] | Won / lost |
|---|---|---|
| Round-4 notes vs procedures | +9.4 [+5.2, +13.5] | 77 / 32 |
| Notes on current search (Haiku) vs Sonnet files | −0.2 [−4.5, +4.1] | 51 / 52 (468 paired) |

Things to know before comparing these numbers:

- **Files arms score fewer than 480 tests.**
  - Files and no-memory arms skip 11 to 25 tests. These are tests where the isolation check found the shell reading
    outside the run's folder (the `BREACH` check in `evals/adapters/dolphinbench/__init__.py`), or where `claude`
    failed.
  - Skipped tests are left out of the score, not counted as wrong.
- **The files baseline moves between sessions** (38.5% to 47.0%). Compare each arm with the files row from its own
  session.
- **The 81.3% run is not held out in the clean sense.** The search fixes behind it were found by reading failures on
  these same 480 tests.
- **Advice routing is not in the $/task column.**
  - `get_advice` and note routing cost about $0.0296 a task for `aip` and $0.0276 for round 4.
  - Those figures are an estimate. Routing was recorded in no per-task row.
- **The judge is not costed.** It is GPT-6 Sol, called through `codex exec` on a ChatGPT sign-in
  (`judge_shim.py`).
- **Wall-clock time was not recorded** for the test sessions.
- **OpenViking build times were recorded.** The `openviking` index took 1,847 s to build and `openviking-runs` took
  553 s, as their build specs record.

## Upstream dataset and license

- **Dataset:** [mem0ai/dolphinbench](https://github.com/mem0ai/dolphinbench), Apache-2.0.
  - Pinned at commit `81cb6f8405b40a9e76089cef650806a80af06ea2` in `evals/benchmarks/dolphinbench.yaml`, with the
    sha256 of its manifest.
  - `python3 -m evals.adapters.dolphinbench fetch` clones it into `data/dolphinbench/release` and builds the grader's
    venv with `uv`.
- **Personas:** Morgan, Alex and Riley, with their histories, are the dataset's own synthetic personas.
- **Splits:** the split files list public test ids only.
  - `climb.json` and `climb-*.txt` are written by `python3 -m evals.adapters.dolphinbench.climb split`.
  - `folds.json` is written by `advice folds`, and `climb-folds.json` by `climb folds`.
  - All of these splits are deterministic (fixed seed). Run them with `--check` to confirm you get the same files.

## Environment (names only)

| Name | Used for |
|---|---|
| `AMPUP_BENCH_HOME`, `AMPUP_BENCH_CHECKOUTS`, `CLAUDE_TOKEN_DIR` | harness folders (see `common/evals/__init__.py`) |
| `CLAUDE_BIN`, `CODEX_BIN` | the agent CLIs (defaults: `claude`, `codex` on PATH) |
| `MEMSTORE_BIN` | the AmpUp Memory binary (default: `ampup-memory` on PATH, then `memstore`) |
| `AMPUP_MEMORY_PLATFORM`, `MEMSTORE_REST_URI`, `MEMSTORE_EMBED` and the store's other `MEMSTORE_*` / `AMPUP_MEMORY_*` settings | the catalog and embeddings the memory arms serve from (`serve ... --workspaces` refuses to start without `AMPUP_MEMORY_PLATFORM`; the ampup-memory repo's `tools/dev/env.sh` sets these for its local stack) |
| `MEMSTORE_ADVICE_ROUTE` (set per arm), `OPENROUTER_API_KEY` | get_advice routing through OpenRouter (`aip` and the climb arms) |
| `MODEL_URL`, `MODEL_KEY` | the model endpoint `advice learn` and `advice route` call; the published runs pointed it at `evals/claude_shim.py` |
| `DOLPHINBENCH_DEFER_GRADE`, `DOLPHINBENCH_JUDGE_WORKERS`, `DOLPHINBENCH_JUDGE_RATE_WAIT` | grading after the run, judge concurrency, waiting when the judge is rate-limited (429) |
| `DOLPHINBENCH_FOLDS`, `DOLPHINBENCH_CLAUDE_STOP_AT` | another folds file; a stop time for long Claude Code sessions |
| `MEM0_API_KEY` or `MEM0_KEY_FILE`, `MEM0_USER_PREFIX` | the Mem0 Platform arm (branch) |
| `CLAUDE_CODE_OAUTH_TOKEN` | the Claude Code subscription sign-in `claude -p` runs on |

## Running the arms

```bash
python3 -m evals.adapters.dolphinbench fetch                 # the pinned release, its venv, the per-test cache
python3 -m evals run dolphinbench --arms files,memstore --model haiku55-claude-code-sub \
    --tasks smoke --on local --dry-run --allow-unpinned       # checks the plan, calls nothing
```

- **Which tree to run from.**
  - **The agent.** New runs need the branch overlay. Its `specs.py` and `models.yaml` allow
    `haiku55-claude-code-sub`, which is Claude Code on your subscription.
  - **Why the main line won't run.** It marks `haiku55-claude-code`, the model the published sessions used, as
    recorded-only. It also refuses its Codex fallback for this adapter, and its `dolphinbench.yaml` has no
    `judge.via: codex`.
- **`files`**
  - Needs only `claude`, `codex` (for the judge) and the dataset.
  - Each test runs in its own folder, with Claude Code's sandbox.
- **`memstore`, `aip`, the `climb-*` arms and the Sonnet `climb-*` arms**
  - These serve a goal build through `ampup-memory serve org <port> bench --workspaces`, which needs an Iceberg REST
    catalog.
  - The simplest local one is the ampup-memory repo's `tools/dev/docker-compose.yml` + `tools/dev/polaris-init.sh`,
    sourced through `tools/dev/env.sh` (Polaris + an S3-compatible store). `ampup-memory serve --local` holds a
    single store. The workspace arms need the catalog.
  - Make the build with `python3 -m evals.adapters.dolphinbench corpus`, then `python3 -m evals build dolphinbench`.
    This calls models: Haiku 5.5 for extraction and Opus 5.5 for compiling. The published build's spend was not
    recorded per task.
  - Then change the arms' `build: {id: 69e797f228, ...}` to your build's id.
  - The published build manifest is not shipped. It held machine paths, and the catalog it pointed at no longer
    exists.
- **The practice → learn pipeline** produces the notes that the `climb-*` arms read:
  1. `python3 -m evals.adapters.dolphinbench.climb split --check` and `climb folds`, which write the train, validation
     and test split and its folds.
  2. Run the practice arms on train and validation, for example
     `python3 -m evals run dolphinbench --arms climb-r2-practice --tasks climb-train ...`.
  3. `python3 -m evals.adapters.dolphinbench.advice runs <session> <arm> <out>` gathers the graded runs.
  4. `advice learn <out>` writes a note per situation. AmpUp Memory does this with Opus 5.5 through `MODEL_URL`.
  5. `advice route <out> --split <split>` writes `served/<task>.md` for each test.
     `climb pooled` / `climb route` do the same with every persona's train runs in one store.
  6. Each round's version is kept only if it beats the best validation score, and the best version runs once on the
     test split.
- **Notes pins.** The notes arms pin `notes:` and `notes_sha256:` to the published round's `served/` folder, which is
  not shipped because it is run output. Point `notes:` at your `served/` folder and update the sha256, or run with
  `--allow-unpinned`.
- **Mem0 and OpenViking arms** come from the branch overlay.
  - **`openviking`.** Build it with `evals/builds/dolphinbench/openviking_ingest.py`. That needs `openviking-server`
    0.4.23, an OpenRouter key for embeddings, and a summary model.
  - **`openviking-runs`.** Build it with `common/evals/builds/openviking_runs_ingest.py`.
  - **Restoring the published OpenViking indexes is not possible.** Their archive URLs
    (`${EVALS_DURABLE_URL}/...`) were never uploaded.
  - **`mem0-runs`.**
    1. Make a store in your own Mem0 Platform account with `common/evals/builds/mem0_ingest.py` (`docs`, `episodes`,
       `add`, `export`) into `${AMPUP_BENCH_HOME}/mem0-work/dolphinbench`.
    2. Copy the export's counts and `memories_sha256` into `evals/builds/dolphinbench/mem0-runs.yaml`.
    3. Run `python3 -m evals build dolphinbench/mem0-runs`.
  - **The practice runs.** Both `*-runs` arms index the 180 graded practice runs in
    `results/dolphinbench/climb-r4/advice/runs/pooled.jsonl`. Produce that file with the pipeline above.
- **Analysis.**
  - `results/dolphinbench/opus-test-480/compare.py` and `results/dolphinbench/sonnet-climb-test-480/compare.py` pair
    sessions' rows.
  - `learning_cost.py` totals what learning the notes cost.
  - The rows themselves are not shipped. The per-task CSVs published beside the README are the scored rows.

## What can't be rerun as published, and why

- **Claude Code subscription runs.**
  - Every agent run went through `claude -p` on a Claude Code subscription, and the judge went through Codex on a
    ChatGPT sign-in.
  - You can rerun them on your own subscriptions, but neither one gives billed cost or a fixed model snapshot.
  - Some compile calls named Opus were answered by Sonnet 5.5 through `claude_shim.py --answer-with`. The build's
    notes recorded this.
- **The memory store.** The published goal build `69e797f228` lived in a shared catalog that no longer exists. A
  rebuild gives another id and other facts and procedures.
- **The in-sample session's commits.** `main-test-480` (81.3%) and `sonnet-test-480` ran on harness commits that were
  never merged to the main line. The arms and code shipped here are the main-line versions.
- **The Mem0 and OpenViking arms are branch only.**
  - They come from a branch that was never merged.
  - `mem0-runs` searched a hosted Mem0 Platform store in an account that is not public. mem0's own extraction runs on
    the Platform, so a new store will hold other memories.
  - The OpenViking index archives were never uploaded.

Not included: the internal run orchestration (`evals/adapters/dolphinbench/run/`), the published build manifests,
served notes, traces and raw rows, the adapter's internal README, and the branch's `openviking-learned` arm (no
published number; the overlay's `openviking_learned.py` still carries the branch's DolphinBench support for it).
