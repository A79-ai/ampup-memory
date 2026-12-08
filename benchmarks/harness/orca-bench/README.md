# ORCA-bench harness

This folder holds the code that ran and graded AmpUp Memory's ORCA-bench numbers. It covers the arm and build specs, the
adapter, the gateways that serve memory to the agent, and the practice → learn → serve pipeline that made the advice.
It holds no traces, learned notes, served advice or results.

**Benchmark.** ORCA-bench (https://github.com/ORCA-bench/ORCA-bench, Apache-2.0; arXiv 2607.28545) asks an agent to
find the root cause of an incident in a running microservice system from its telemetry. There are 293 tasks drawn from
50 incidents: 132 Medium, 121 Hard and 40 healthy controls. The agent is terminus-2 under Harbor, capped at 150 steps.

## What it reproduces

All rows use Haiku 5.5 through OpenRouter. Accuracy is over the 253 incident tasks. The difference is against no
memory, with a 95% CI from a paired bootstrap over incidents (10,000 resamples, seed 0). Cost is the OpenRouter charge
per task, averaged over all 293 rows.

| Arm (spec in `evals/arms/orca-bench/`) | Accuracy | vs none | Cost/task |
|---|---|---|---|
| `none` | 6.3% (16/253) | | $0.0329 |
| `openviking` (search over the 464-file corpus) | 9.1% | +2.8 [−0.8, +7.2] | $0.0307 |
| `openviking-learned` (plus its own learned experiences) | 11.1% | +4.7 [+0.0, +10.4] | $0.0325 |
| `ampup-nogoal-cold` (procedure only, no runs yet) | 10.3% | +4.0 [+0.4, +8.4] | $0.0285 |
| `ampup-goal-cold` | 7.9% | +1.6 [−1.7, +4.8] | $0.0271 |
| **`ampup-nogoal-notes`** (learned notes) | **35.2% (89/253)** | **+28.9 [+20.4, +37.5], 75 won / 2 lost** | **$0.0242** |
| `ampup-goal-notes` (notes, with a goal) | 32.8% | +26.5 [+16.5, +36.8] | $0.0255 |
| `ampup-nogoal-notes-day1-full` (after 135 runs; separate session) | 16.2% | +9.9 [+4.4, +16.0] | $0.0268 |
| `ampup-nogoal-notes-day2-full` (after 284 runs; separate session) | 19.8% | +13.4 [+5.9, +21.9] | $0.0283 |
| `openviking-runs-f1/f2` (OpenViking over the corpus plus the graded runs; later session) | 7.9% | +1.6 [−2.4, +6.3] | $0.0256 |
| `mem0-runs-f1/f2` (Mem0 Platform over the corpus plus the graded runs; Haiku via `claude -p`, later session) | 8.3% | | not recorded |

Rows from other sessions:

- **Mini set** (the 132 Medium tasks, `--size mini`):
  - `none` scores 12.9%.
  - `ampup-nogoal-notes` scores 55.3% at $0.021.
  - `ampup-nogoal-passages` (notes plus linked procedures) scores 41.7%.
  - `ampup-nogoal-procs` (procedures only) scores 11.4%.
  - Sonnet 5.5 alone, through OpenRouter, scores 40.2% at $0.517 (`orca-bench/runs/sonnet-sub-1/rejudge_openrouter.py`).
- **Sonnet 5.5 and Opus 5.5 through `claude -p`:**
  - Sonnet alone scores 17.8%.
  - Sonnet with `ampup-nogoal-notes-sonnet` scores 58.9%.
  - Opus alone scores 40.7%.
  - These costs are API-equivalent estimates, not charges: $0.40, $0.385 and $0.97 per task.
- **Learning:** one learn day with Opus 5.5 cost about $0.9 (`orca-bench/runs/ampup-curve-1/curve.py`).
- **Wall-clock time:** not recorded.

The judge is each task's own `check_prediction.py`, calling GPT-6.1 Sol at high effort through the Codex CLI
(`orca-bench/scripts/judge_codex.py`). Compare arms within one session, not with numbers graded by the paper's
GPT-5.4.

## Layout

The folder mirrors the private repo's paths. `harness/assemble.sh <out> orca-bench` lays it over `harness/common` to
make one runnable tree.

- `evals/benchmarks/orca-bench.yaml`: the benchmark. Defines task splits (`smoke`, `pilot`, `mini`, `main`,
  `fold1-score`, `fold2-score`), the judge and the bench host.
- `evals/arms/orca-bench/*.yaml`, `evals/builds/orca-bench/*.yaml`: the arms and the memory builds they read.
- `evals/adapters/orca.py`, `evals/importers/orca.py`: run trials on the bench host, and read Harbor's results.
- `evals/remote/setup-orca.sh`: prepares a bench host made from the bench VM's disk.
- `evals/advice/`: the shared advice pipeline (`ampup_fold.sh`, `route_repair.py`, `repair_pinned.py`,
  `relocate_store.py`, `exp_runs.py`, `leak_scan.py`).
- `orca-bench/runs/*/`: per-experiment scripts. These include `advice_runs.py`, `learn.sh`, `split.py`, `curve.py`
  and `full.py`; the metering proxies (`tools/meter.py`); the kb gateways (`kb/kb_proxy*.py`); and the in-container
  `kb_search` / `get_advice` wrappers (`kb/bin*/`). Each folder also has its fold split files (`split/fold*_{learn,score}.txt`).
- `orca-bench/scripts/`: make per-arm task packages, judge, rejudge, compare, and the VM run scripts.

## Environment variables (names only)

| Variable | Used for |
|---|---|
| `OPENROUTER_API_KEY` | every agent and router call (the only key a run reads) |
| `OPENROUTER_KEY_FILE` | the pipeline scripts read the key from this file |
| `MEMSTORE_BIN` | the `ampup-memory` binary for the pipeline scripts (`curve.py` falls back to `ampup-memory` on `PATH`) |
| `AMPUP_BENCH_HOME` | scratch: stores, archives, logs (default `/var/tmp/ampup-bench`) |
| `AMPUP_BENCH_CHECKOUTS` | where the ORCA-bench checkout and task packages live (default `~/bench-checkouts`) |
| `TASKS` | `advice-1/learn.sh`: the ORCA-bench task packages |
| `EVALS_ON_VM` | `1`: run on the bench host itself (see below) |
| `ORCA_BENCH_VM`, `ORCA_BENCH_ZONE`, `EVALS_GCP_PROJECT` | reaching a GCE bench host with `gcloud compute ssh` |
| `EVALS_DURABLE_URL` | where built workspaces and checkpoint archives are kept (a bucket URL), if anywhere |
| `MEM0_API_KEY` (or `MEM0_KEY_FILE`) | the Mem0 Platform arm |
| `CLAUDE_TOKEN_DIR` | the `claude -p` shim models only |

## Running

**The simplest route is to run on the bench host itself with `EVALS_ON_VM=1`.**

1. Set up a Linux host with Docker. Put ORCA-bench, Harbor, the 755 task packages and the telemetry snapshot cache
   under `/opt/orca`, as `harness.root`, `harness.tasks` and `harness.snapshot` in `orca-bench.yaml` expect.
2. Run `evals/remote/setup-orca.sh` as root, with `ROOT` set to the assembled tree.
3. With `EVALS_ON_VM=1`, the adapter runs its commands locally instead of over ssh. Outside GCE, the VM name falls
   back to the hostname.

`--dry-run` only checks the specs and prints the plan: it runs nothing on the host. A real run's preflight runs `sudo`
commands on the host. It kills leftover Harbor jobs, prunes Docker networks, and schedules a backstop
`shutdown -h +720`, so the host powers off 12 hours later. Use a dedicated bench host, or cancel the shutdown with
`sudo shutdown -c`.

```bash
harness/assemble.sh ~/ampup-bench orca-bench && cd ~/ampup-bench
export OPENROUTER_API_KEY=... EVALS_ON_VM=1
python3 -m evals run orca-bench --arms none --model haiku55 --tasks smoke --on local --dry-run
python3 -m evals run orca-bench --arms none --model haiku55 --size mini      # real run: spends OpenRouter credit
```

To drive a GCE bench VM from another machine instead, set `ORCA_BENCH_VM`, `ORCA_BENCH_ZONE` and
`EVALS_GCP_PROJECT`, and leave `EVALS_ON_VM` unset. `--on vm` splits a run across spot copies (`evals/vms.yaml`).

**Grading** happens after the run: `python3 -m evals judge orca-bench --session <session>`. It uses `judge_codex.py`, the
ORCA-bench venv and the tasks under `${AMPUP_BENCH_CHECKOUTS}/orca-bench/`.

### Memory arms against a local `ampup-memory serve --local` store

Every AmpUp arm reads one build, `orca-bench/memstore`.

1. **Build it.** `python3 -m evals build orca-bench/memstore` makes a `serve --local` store under
   `${AMPUP_BENCH_HOME}/stores/<id>`. It loads the 464-file corpus listed in
   `orca-bench/runs/openviking-arm-1/kb/corpus_manifest.tsv`, and the extracted facts.
   - Regenerate the facts with `orca-bench/runs/memstore-arm-1/build/extract_facts.py` and `gofe_to_memstore.py`.
     The recorded `facts.jsonl` files are not shipped.
2. **Serve it.** On the bench host, the adapter serves the store with `ampup-memory serve <scope> <port> bench --local
   <store>` in an `ubuntu:24.04` container. It also starts the arm's gateway (`serve.gateway`, for example
   `memstore-arm-1/kb/kb_proxy_memstore.py --mode passages`).
3. **Reach it from the task.** The task container reaches the gateway as `kb.internal:<port>` through the `kb_search`
   and `kb_read` wrappers in `serve.bin`.
4. **Add advice.** A `get_advice` command prints the arm's pre-routed advice file for the task, from `advice.path`.

Other arms read other memory:

- `none` reads nothing.
- `openviking*` serves an OpenViking 0.4.23 workspace (`evals/builds/orca-bench/openviking*.yaml`).
- `mem0-runs-f*` searches a Mem0 Platform collection through `mem0-runs/kb/kb_proxy_f*.py`.

### The practice → learn → serve pipeline (how `advice.path` folders are made)

1. **Practice.** Run `none` on the full set. A task's trials serve as practice for the *other* fold. Each fold
   learns from `split/fold<k>_learn.txt` and is scored on `split/fold<k>_score.txt`, so no task's advice comes from
   its own runs.
2. **Compile.** Set the neutral goal (`evals/goals/neutral-orca.json`) on the built store, compile it, then freeze a
   copy as `<store>.pristine`. Use `evals/advice/relocate_store.py` to move it, since a local store records absolute
   paths.
3. **Record, learn, route.** Run `evals/advice/ampup_fold.sh orca-bench/runs/ampup-nogoal-1 <fold> <store>` for
   each fold (`advice-1/learn.sh` is the older single-script form). The steps:
   - Reset to the pristine copy.
   - `advice_runs.py record` posts the fold's practice runs and their rewards.
   - `ampup-memory advice org --local` learns notes with Opus 5.5.
   - `advice_runs.py route` asks `POST /advice` for each scored task, with Haiku 5.5 as the router.
   - The store is archived.

   Every model call goes through `tools/meter.py`, which logs tokens and cost.
4. **Repair and split.**
   - `route_repair.py` / `repair_pinned.py` restore router-shortened situation keys, which gives `served-repaired/`.
   - `ampup-split-1/split.py` cuts each served file into `nogoal-notes/` and `nogoal-procs/`.
   - The cold arms skip the record and learn steps.
   - The day curve (`ampup-curve-1/curve.py`, `ampup-curve-full-1/full.py`) checkpoints after each learn day.
   - The Sonnet arm reruns the whole pipeline on Sonnet's own practice runs (`ampup-nogoal-sonnet-1/learn.sh`).

**Pins.** Every arm and build keeps its recorded `sha256` (folder content hash or archive hash). A folder you
regenerate will not match. Either run with `--allow-unpinned` (the manifest records that), or replace the `sha256:`
line with the new pin, which `evals.specs.content_hash` prints. The reader group is `bench` here; the published runs
used another group name. A rebuilt store and gateway agree on it, but replaying a recorded store would not.

## What cannot be rerun publicly, and why

- **The bench VM image.** The published runs used a GCE disk snapshot with ORCA-bench, Harbor, the task packages and
  a 755-task telemetry cache already in place. The image is not public. You build an equivalent host from the
  upstream repo, and the setup script expects that layout.
- **The judge.** Grading ran GPT-6.1 Sol through the Codex CLI on a ChatGPT sign-in. Any Codex sign-in works, but the
  judge model available to it may differ, so scores are comparable only within a session you grade yourself.
  `sonnet-sub-1/rejudge_openrouter.py` shows an OpenRouter-based rejudge.
- **The `claude -p` subscription models.** These are the Sonnet/Opus rows and the Mem0 arm's Haiku. They ran Claude
  Code on a subscription through `evals/claude_shim.py`, with no per-call price. Rerun them through OpenRouter for
  billed numbers.
- **Artifacts.** None of the recorded artifacts ship:
  - learned notes and served advice;
  - the practice trials (`results/orca-bench/full755-gcp`);
  - `facts.jsonl`, the built workspaces and the checkpoint archives;
  - the Mem0 Platform collections.

  Regenerate them with the pipeline above. Their pins will differ.
