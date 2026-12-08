# SWE-ContextBench (Full)

The code that ran and graded AmpUp Memory's SWE-ContextBench numbers. Each file sits at the path the published run used. Lay it over `harness/common` to get a tree you can run:

```bash
harness/assemble.sh ~/ampup-bench swe-context-bench
cd ~/ampup-bench
python3 -m evals run swe-context-bench-full --arms none,ampup-nogoal-notes --model haiku55-codex --size full
```

`.manifest.tsv` lists every file, the private path it came from, and whether it was edited. Most edits move paths into environment variables or reword internal references. A few change behaviour slightly, and the manifest notes each one:
- a legacy prompt string;
- the meter's HTTP-Referer;
- a `mkdir`;
- the defaults in `relocate_store.py`.

`.common-requests.txt` lists what this folder needs from `harness/common`.

## Published numbers this reproduces

One session (`2026-10-22-full-swe-arms`). Five arms, 357 targets, 2 runs each. Agent: Claude Haiku 5.5 in Codex CLI 0.161.0 at medium effort, through OpenRouter, with a 900 s limit. Graded by the official SWE-bench harness at upstream `12ad6ab`.

**Headline: 217 scored targets, the ones with no same-PR historical task.** This rule was committed before the full run.

| Arm (`evals/arms/swe-context-bench-full/`) | Resolved | vs `none` (95% CI) | $/task run |
|---|---|---|---|
| `none` (no memory) | 27.6% | | $0.0219 |
| `openviking` (OpenViking 0.4.23 search) | 29.7% | +2.1 [−1.2, +5.5] | $0.0227 |
| `openviking-learned` (OpenViking + its own learning) | 29.3% | +1.6 [−1.2, +4.6] | $0.024 |
| `ampup-goal-notes` (AmpUp search + learned note, goal) | 30.0% | +2.3 [−0.5, +5.1] | $0.0245 |
| `ampup-nogoal-notes` (AmpUp search + learned note, no goal) | **30.6%** | **+3.0 [+0.2, +5.8]** | $0.025 |

**All 354 scored targets** (the benchmark's own definition):

| Arm | Resolved | vs `none` |
|---|---|---|
| `none` | 34.2% | |
| `openviking` | 35.3% | +1.1 [−1.1, +3.4] |
| `openviking-learned` | 36.3% | +2.1 [0.0, +4.2] |
| `ampup-goal-notes` | 36.2% | +2.0 [−0.1, +4.1] |
| `ampup-nogoal-notes` | 36.2% | +2.0 [0.0, +4.0] |

On all 354 targets, no arm's interval excludes 0.

Reference row from a separate session (`2026-10-22-full-swe-sonnet-sub`): Sonnet 5.5 with no memory, through the `claude -p` shim. It scored 35.5% on the 217 and 40.7% on the 354. Its cost is API-equivalent and was not billed: $0.178 and $0.163 per task run.

Confidence intervals are paired bootstraps by task: 10,000 resamples, seed 0 (`evals/stats.py`). These are the ledger's recomputed intervals. The originally published ones differ slightly by resampling: for example, the headline was published as [+0.5, +6.0].

The 220-target subset (217 of them scored) is every Full target minus those whose fixing PR names a historical task. It depends only on upstream data, and `own_fix.same_pr(<cases dir>)` computes it. `report_full_arms.py` reads it through `own_fix.sets()`, which by default takes the `pull_numbers` from `own-fix.json`. That file is the output of `own_fix.py check`, which reads the restored learned builds, and it is not shipped. Without the learned builds, pass `pull_numbers` from the upstream cases instead.

## Upstream data (not included)

- **Tasks and grader:** [github.com/jiayuanz3/SWEContextBench](https://github.com/jiayuanz3/SWEContextBench) at commit `12ad6ab14e18e9378e1e293c9edbc3f7ce43d27b`.
  - **No license is stated upstream**, so none of its task data is redistributed here.
  - This folder ships only the public instance-id lists (`swe-context-bench/data/full/*_ids.txt`).
  - `prepare_full.py` regenerates those lists and checks them.
- **Historical experience:** `SWEContextBench_Experience.parquet` from [huggingface.co/datasets/jiayuanz3/SWEContextBench](https://huggingface.co/datasets/jiayuanz3/SWEContextBench). It has the same (unstated) license. `prepare_full.py` checks its sha256: `e10d4521…`.
- **Task images:** the official SWE-bench images, `swebench/sweb.eval.x86_64.<id>`.

Prepare the data like this:

```bash
git clone https://github.com/jiayuanz3/SWEContextBench swe-context-bench/vendor/SWEContextBench
git -C swe-context-bench/vendor/SWEContextBench checkout 12ad6ab14e18e9378e1e293c9edbc3f7ce43d27b
# Put the experience parquet at swe-context-bench/.cache/full/experience.parquet, then:
python3 swe-context-bench/scripts/prepare_full.py      # writes swe-context-bench/data/full/{tasks.jsonl,manifest.json,...}
python3 swe-context-bench/scripts/prepare_case_aliases.py
```

`evals/remote/setup-swe.sh` does the same on a VM. It also installs Docker, Codex CLI 0.161.0 (sha256-checked) and openviking 0.4.23.

## Environment variables (by name)

| Variable | Needed for |
|---|---|
| `OPENROUTER_API_KEY` | Every run: the solver's model calls go through `evals/or_proxy.py` |
| `AMPUP_BENCH_HOME` | Stores, caches and work folders. The default is `/var/tmp/ampup-bench`. A local store is served only at the path where it was built |
| `AMPUP_BENCH_CHECKOUTS`, `CLAUDE_TOKEN_DIR` | Read by common specs. `CLAUDE_TOKEN_DIR` matters only for `claude -p` shim models |
| `MEMSTORE_BIN` | The AmpUp Memory engine binary. If unset, `ampup-memory` (or `memstore`) on `PATH` is used |
| `EVALS_MEMSTORE_STORES` | Optional: where local stores live. The default is `$AMPUP_BENCH_HOME/stores` |
| `EVALS_DURABLE_URL` | Optional: a durable copy of build archives (the OpenViking workspaces are fetched from there) |
| `SCB_MEMORY_TOKEN_FILE` | Set by the adapter for the memory gateway. You don't set it |
| `OPENROUTER_KEY_FILE`, `ADVICE_PORT_BASE`, `ADVICE_ARGS`, `MAX_USD` | The learn pipeline only (`evals/advice/...`) |

## Running each arm against a local AmpUp Memory store

All four memory arms reach their memory through one gateway, `evals/adapters/drivers/swe_memory_gateway.py` (`memory_protocol: cases-v1`). The arms see the same historical cases, through the same tool names.

1. **Build the search store** (`evals/builds/swe-context-bench/memstore.yaml`, `store: local`, workspace `swe_context`):

   ```bash
   python3 -m evals build swe-context-bench/memstore
   ```

   This loads the 1,006 historical cases as episodes, one per case, about their repository. It writes a `serve --local` store under `$EVALS_MEMSTORE_STORES`. Its source is `results/swe-context-history/full-v5/experiences.jsonl`: one recorded Codex/GPT-6 Luna attempt per historical issue. That file is a derived result and is not shipped (see below).

2. **Run.** The adapter starts `ampup-memory serve <scope> <port> bench --local <store>` itself, one server per store and scope, behind the gateway:

   ```bash
   python3 -m evals run swe-context-bench-full --arms none,ampup-nogoal-notes,ampup-goal-notes --model haiku55-codex --size full
   ```

   - `none` needs no memory.
   - `ampup-goal-notes` and `ampup-nogoal-notes` also serve a pinned advice folder (`evals/advice/swe-context-bench/full/{goal,nogoal}-1-notes/served`, checked by sha256). Those folders are learned artifacts and are not shipped, so these arms need the learn step below first.
   - `openviking` and `openviking-learned` restore the OpenViking 0.4.23 workspace named in their build spec, also by sha256. The adapter starts `openviking-server` from `/opt/evals/bin` (`setup-swe.sh`).

3. **Learn the advice** (code only; this is how the pinned folders were made):

   1. Run `evals/advice/swe-context-bench/compile_goal.sh` to compile the goal (`evals/goals/swe-context.json`, or `neutral-swe-context.json` for no goal) over the 1,006 cases.
   2. Run the practice runs: `python3 -m evals run swe-context-practice --arms none` (Haiku, no memory, graded with swebench 5.0.2).
   3. Run `evals/advice/ampup_fold.sh evals/advice/swe-context-bench/{goal,nogoal}-1 1 <store>`. It records the graded runs, learns notes and routes each target.
   4. Run `full/route_full.py`, then `leak_scan.py`, `split_served.py` and `full/assemble.py`.
   5. Run `full/own_fix.py` to compute the subset.

   `openviking-learned` is trained by common's `evals/builds/openviking_learned.py` on the same practice records.

   Two pieces of common are needed for this step:
   - The practice and history adapters must be registered in common (`.common-requests.txt`, item 1).
   - The VM pool is `swe-practice` (item 2).

## Expected cost and time (from the ledger and the build specs)

| Item | Cost | Time |
|---|---|---|
| Scored run (Haiku), per task run | $0.020–$0.025 (OpenRouter's charge, logged per call) | not recorded for the full run. Lite's 99 × 2 × 5 arms took 97 min on 50 VMs × 8 workers |
| Full session (357 × 2 × 5 arms) | about $80, from per-run costs | not recorded |
| OpenViking index build | $1.36 | 401 s |
| OpenViking-learned training | $7.67 (plus the $1.36 index) | not recorded |
| AmpUp goal compile, 1,006 sources | $24.25 goal / $21.45 no goal | not recorded |
| AmpUp learn + route | $14.72 goal / $6.99 no goal | not recorded |
| Haiku practice runs | $12.32 | not recorded |

## What can't be rerun publicly, and why

- **The pinned advice and OpenViking archives.** The served advice folders, built manifests and OpenViking workspace archives are artifacts and are excluded. The arms check them by sha256, so a rerun learns them again, and the result is a new build, not the published one.
- **The goal-era engine.** The canonical advice was learned and routed with engine commit `d449757`. It used `goal set` / `goal compile`, which `compile_goal.sh` and `ampup_fold.sh` call. The current public `ampup-memory` has no `goal` commands, so the learn step as written needs that build.
- **The historical corpus.** `experiences.jsonl` (1,006 Codex/GPT-6 Luna attempts) is a derived result and is not shipped. `swe-context-bench/scripts/generate_history.py` regenerates it, but the cost is large and the model output will differ.
- **The `claude -p` shim reference row.** It needs a Claude Code subscription, and `shim_reachable` from the orca-bench folder.
- **`compare.py`** (`results/tau2-banking/2026-10-22-full-tau2-sonnet-sub/compare.py`, the cross-benchmark Sonnet table) runs only in a tree assembled with orca-bench and tau2-banking as well.
