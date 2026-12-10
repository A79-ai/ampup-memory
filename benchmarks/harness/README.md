# Benchmark harness

This is the code as it ran each published number on the [benchmarks page](../README.md): adapters, run scripts,
graders, prompts, configs, the patches applied to upstream benchmarks, and the analysis scripts. It holds no datasets
(each folder links its upstream dataset), no traces, no learned notes, no memory stores and no result rows. The
per-task scores behind every published figure are in [../results/](../results/), and the figures themselves in
[../numbers.json](../numbers.json).

The harness was written for a private evaluation repository and published from it, file by file, with internal paths,
cloud projects and accounts replaced by environment variables. [../MANIFEST.tsv](../MANIFEST.tsv) lists every file,
where it came from, and what was changed. One change is a fix made after publishing: ORCA-bench's `--dry-run` used to
run `sudo` on the bench host and schedule its shutdown; now it only checks the specs and touches no host.

## Layout

| Folder | Benchmark | How it runs |
|---|---|---|
| [common/](common/) | shared: the `python -m evals` runner, memory builds (AmpUp Memory, OpenViking, Mem0), the `claude -p` endpoint, the OpenRouter proxy, statistics, `paired_bootstrap.py` | |
| [orca-bench/](orca-bench/) | ORCA-bench | `python -m evals`, assembled |
| [dolphinbench/](dolphinbench/) | DolphinBench | `python -m evals`, assembled |
| [crmarena-pro/](crmarena-pro/) | CRMArena-Pro | its run scripts, in a tree assembled with `common/` |
| [longmemeval-s/](longmemeval-s/) | LongMemEval-S, and the Mem0-harness comparison | `python -m evals`, assembled; the comparison on [locomo/](locomo/)'s scripts |
| [swe-context-bench/](swe-context-bench/) | SWE-ContextBench | `python -m evals`, assembled |
| [tau2-banking/](tau2-banking/) | τ²-bench banking | `python -m evals`, assembled |
| [locomo/](locomo/) | LoCoMo on Mem0's memory-benchmarks harness | its own scripts |
| [alfworld/](alfworld/) | ALFWorld | its own scripts |

A benchmark folder keeps its files at the paths the runs used (`evals/adapters/...`, `evals/arms/<benchmark>/...`,
`orca-bench/scripts/...`, `suites/...`), so the specs and scripts find each other once it is laid over `common/`:

```sh
harness/assemble.sh ~/ampup-bench orca-bench        # common/ + orca-bench/ in one tree (a git checkout)
cd ~/ampup-bench
python3 -m evals sizes orca-bench
python3 -m evals run orca-bench --arms none,ampup-nogoal-notes --model haiku55 --size full --on local --dry-run
```

`--dry-run` prints the plan and runs nothing. Each folder's README says which published numbers it reproduces, what
a run costs, and how to run each arm.

## What a rerun needs

Nothing here runs on AmpUp's accounts. A rerun brings its own:

- **Model access.** An OpenRouter key (`OPENROUTER_API_KEY`) for the arms that ran on the OpenRouter API. A Claude
  Code subscription for the arms that ran through `claude -p` (`CLAUDE_CODE_OAUTH_TOKEN`, files under
  `CLAUDE_TOKEN_DIR`). A ChatGPT sign-in for the Codex CLI, which judged ORCA-bench, DolphinBench, one τ²-bench task
  and the Haiku LongMemEval-S session. `common/evals/keys.py` passes `OPENROUTER_API_KEY` to models and drops every
  other `*_API_KEY` from the environment.
- **A Mem0 account** for the Mem0 Platform arms (`MEM0_API_KEY`). The published Mem0 stores lived in an account that
  is not public, and Mem0 extracts its own memories, so a new store holds other memories.
- **Docker**, for the task containers of ORCA-bench, SWE-ContextBench and ALFWorld, and the upstream benchmarks
  checked out where `AMPUP_BENCH_CHECKOUTS` points (default `~/bench-checkouts`).
- **AmpUp Memory**: the public `ampup-memory` binary on the PATH (or `MEMSTORE_BIN`). The harness calls the engine
  by its earlier name, memstore, and sets `MEMSTORE_*` settings, which `ampup-memory` reads as `AMPUP_MEMORY_*`.
- **Python 3.11+** with PyYAML, and `AMPUP_BENCH_HOME` for stores and caches (default `/var/tmp/ampup-bench`; keep
  it the same between building a store and serving it, because a local store's catalog holds absolute paths).
- **Optionally, cloud VMs** to split a run (`--on vm`): `EVALS_GCP_PROJECT`, `EVALS_GCP_REGION`, `EVALS_GCP_NETWORK`,
  `EVALS_GCP_SUBNET`, `EVALS_GCS_BUCKET`, `EVALS_GCP_SERVICE_ACCOUNT`, `EVALS_IMAGE_PROJECT`
  (`common/evals/vms.yaml`). The published mini and full runs used this; a local run gives the same rows, slower.

**Notes and stores are rebuilt, not shipped.** A memory arm reads a store built with
`python -m evals build <benchmark>/<spec>` and served with `ampup-memory serve --local <store>`, and its notes are
learned again from practice runs you make. Arm specs pin the sha256 of the build and the notes folder each published
run read. A rebuild gives new hashes: run with `--allow-unpinned`, or pin the new ones. Extraction and learning are
model output, so rebuilt notes and facts differ from the published ones.

**Statistics.** Every published interval is `python3 common/paired_bootstrap.py BASE.csv ARM.csv` (paired by task,
seed 0, 10,000 resamples), the same tool as `../tools/paired_bootstrap.py`. Run it on the published per-task scores
in `../results/` to check a number without rerunning anything.

## What can't be rerun as published

The engine is the gap every benchmark shares: the runs pinned AmpUp Memory by commit while it was still developed
privately (`common/evals/memstore.lock`). Use the public release nearest the run's date; later engines may score
differently. The rest, per benchmark, from each folder's README:

| Benchmark | What is missing, or differs from the published run |
|---|---|
| [ORCA-bench](orca-bench/README.md#what-cannot-be-rerun-publicly-and-why) | The bench VM image (ORCA-bench, Harbor, the task packages and a 755-task telemetry cache) is not public; you build an equivalent host. The judge model behind a Codex sign-in may differ, so grade your own runs together. The Sonnet, Opus and Mem0 rows ran through `claude -p` and carry no price. Learned notes, practice trials, built workspaces and the Mem0 collections are not shipped. |
| [DolphinBench](dolphinbench/README.md#what-cant-be-rerun-as-published-and-why) | The in-sample session (notes on the fixed search) and the Sonnet session ran on harness commits that were never merged; the code here is the main-line version. Every run went through `claude -p` and the judge through Codex, so there is no billed cost or fixed model snapshot. Some procedure-compiling calls made under the Opus model id were answered by Sonnet 5.5. The goal build's catalog no longer exists. The Mem0 and OpenViking arms come from an unmerged branch (here as an overlay); their stores and index archives were never published. |
| [CRMArena-Pro](crmarena-pro/README.md#what-cant-be-rerun-as-published-and-why) | The learned advice, stores and raw rows are not shipped (the rows hold CC BY-NC task content). The original split file is not public; `sets.json` gives the published sets. Sonnet and Opus ran through `claude -p`. The Mem0 store lived in a non-public account, the OpenViking archives were never uploaded, and both arms come from an unmerged branch (here as an overlay). |
| [ALFWorld](alfworld/README.md#what-cannot-be-rerun-publicly-and-why) | Learning used a private engine release and evaluation a debug build with uncommitted changes to its advice code; neither is public, so a rerun tests today's engine. The frozen evidence (call logs, memory store, manifest, rendered advice) stays private. The container image was rebuilt, with a different image id. |
| [SWE-ContextBench](swe-context-bench/README.md#what-cant-be-rerun-publicly-and-why) | The advice was learned with an engine whose `goal` commands the public `ampup-memory` no longer has. The served advice and OpenViking archives are not shipped. The 1,006-task practice history is not shipped; a script regenerates it at large cost, with different output. Sonnet needs a Claude Code subscription. |
| [τ²-bench banking](tau2-banking/README.md#what-cant-be-rerun-publicly-and-why) | The same `goal`-era engine as SWE-ContextBench. The advice, build manifests, OpenViking archives and traces are not shipped. The tau2-bench checkout carried changes beyond the four patches here, which were not reproduced. One task's judge needs a Codex sign-in; Sonnet and Opus need a Claude Code subscription. |
| [LongMemEval-S](longmemeval-s/README.md#what-cant-be-rerun-exactly-and-why) | The 399-question run's commit was kept only on a private archive branch; its adapter, spec, arms and goal are here for reference. The memory build's catalog is gone. The Haiku session's learned arms need notes and OpenViking experiences that are not shipped. The Mem0-harness AmpUp arm's files came from a private side branch. |
| [LoCoMo](locomo/README.md#what-cant-be-rerun-exactly-and-why) | Everything ran through `claude -p` on a subscription, which can fall back to another model on a refusal. The engine commit was private and the stores are not published. Mem0's server wrapper is patched onto Mem0's `main`. `claude_api.py` now turns AmpUp Memory capture off, which the published runs didn't set. |

**Full traces** are a few GB and are not in this repository; they are
[available on request](https://www.ampup.ai/contact?subject=AmpUp%20Memory%20benchmark%20traces#contact-form).

**Folder READMEs quote the run records.** Besides the published figures, they give practice, learning and build
costs, and runs from other sessions, that are not on the benchmarks page. Where a folder README and
[../numbers.json](../numbers.json) differ, numbers.json holds the published value.
