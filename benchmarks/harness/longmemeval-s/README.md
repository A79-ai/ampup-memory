# LongMemEval-S

The code that ran and graded AmpUp Memory's published LongMemEval-S numbers, in two parts:

1. **Goal facts on the `evals` harness** (`python -m evals run longmemeval...`): test-1, the 399 sealed test questions,
   and the 2026-10-22 Claude Haiku 5.5 session on the same questions.
2. **Mem0's own harness** (`mem0-harness/`): AmpUp Memory, Mem0 self-hosted and no memory, plugged one at a time into
   [mem0ai/memory-benchmarks](https://github.com/mem0ai/memory-benchmarks), 120 questions. Its scripts are LoCoMo's
   (`../locomo/scripts/`); only the LongMemEval-specific files are here.

Files keep the paths the published runs used, so `harness/assemble.sh <out> longmemeval-s` lays them over
`harness/common` and `python3 -m evals ...` runs from `<out>`. `.manifest.tsv` lists each file's source and what was
changed.

## Numbers reproduced

| Run | Arm | Score | n | Answerer / judge |
|---|---|---|---|---|
| test-1 (2026-10-18) | `goal`: facts extracted with the LongMemEval goal | **78.7%** (314) | 399 | GPT-5.6 Luna / GPT-4o (official) |
| | `goal-blind`: generic facts, same memory and serving | 57.4% (229) | 399 | |
| | `passages`: 12 best session windows | 59.9% (239) | 399 | |
| | `none`: the whole history | 77.7% (310) | 399 | |
| 2026-10-22-full-lme-arms | `none` | 93.0% (371) | 399 | Claude Haiku 5.5 / GPT-6.1 Sol via Codex |
| | `ampup-notes-k0` / `ampup-goal-notes` / `ampup-nogoal-notes` | 60.9 / 59.9 / 60.7% | 399 | |
| | `openviking` / `openviking-learned` | 58.4 / 58.2% | 399 | |
| Mem0 harness (2026-11-27, 2026-12-01) | AmpUp Memory facts, goal v3 | 89.2% (107) | 120 | Claude Opus 5.5 / Opus 5.5 |
| | Mem0 OSS, self-hosted | 95.8% (115) | 120 | |
| | no memory | 96.7% (116) | 120 | |

Headline: goal facts beat generic facts by +21.3 points (paired bootstrap 95% CI [+15.8, +26.8], seed 0, 10,000
resamples; `harness/common/tools/paired_bootstrap.py`). The Haiku session is the caveat: with a stronger answerer the
whole history (93.0%) beats every memory arm by more than 30 points. On Mem0's harness, AmpUp Memory (89.2%) is below
both Mem0 self-hosted and no memory.

## Dataset and licenses

- LongMemEval-S, `longmemeval_s_cleaned.json` from
  [xiaowu0162/longmemeval-cleaned](https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned) (sha256 pinned in
  the benchmark spec; `python3 -m evals.adapters.longmemeval fetch` downloads it, about 277 MB). Code and data: MIT
  ([xiaowu0162/LongMemEval](https://github.com/xiaowu0162/LongMemEval)). `judge.py` is LongMemEval's
  `get_anscheck_prompt`, MIT.
- `data/longmemeval/{pilot,dev,test}.txt` and `evals/splits/longmemeval/mini.txt` are question-id lists (the public
  ids, unchanged).
- mem0ai/memory-benchmarks: Apache-2.0, used at commit `4b61c5d`.

## Environment (names only)

- `OPENROUTER_API_KEY` (or `LLM_API_KEY`, or a file named by `OPENROUTER_KEY_FILE`): the answerer, the test-1 judge
  and OpenRouter extraction.
- `AMPUP_BENCH_HOME`, `AMPUP_BENCH_CHECKOUTS`, `CLAUDE_TOKEN_DIR`: see `harness/common/evals/__init__.py`.
- `MEMSTORE_BIN` (path to `ampup-memory`) or `MEMSTORE_URL` (a running server): the memory arms.
- `LME_GOAL_BUILD_ID`: the id of your `python -m evals build longmemeval` build, read by the test-1 memory arms.
- Mem0 harness: `BENCH_DIR`, `CLAUDE_TOKEN_FILE`, `EMBED_KEY_FILE`, `MEMSTORE_URL`, `MEMSTORE_SCOPE_MAP`,
  `LOCOMO_SCRIPTS` (see `../locomo/README.md`).

## Running

```
harness/assemble.sh ~/lme-bench longmemeval-s && cd ~/lme-bench
python3 -m evals.adapters.longmemeval fetch
python3 -m evals run longmemeval --arms none --model gpt56-luna-openrouter --tasks smoke --on local --dry-run
```

**test-1 as it ran** (`evals/benchmarks/longmemeval-test1.yaml`, arms in `evals/arms/longmemeval-test1/`):

```
python3 -m evals build longmemeval            # load + goal-blind and goal extraction; prints the build id
export LME_GOAL_BUILD_ID=<that id> MEMSTORE_BIN=$(command -v ampup-memory)
python3 -m evals run longmemeval-test1 --arms none,passages,goal-blind,goal --model gpt56-luna-openrouter --on local
python3 -m evals.adapters.longmemeval.gpt4o_judge longmemeval-test1 <session>   # the official GPT-4o judge
```

The test-1 memory arms read a catalog build through `serve --workspaces` (the adapter starts it, or set
`MEMSTORE_URL`), not a plain `serve --local` store. The Haiku session's arms (`evals/arms/longmemeval/`) read
`store: local` stores: `python -m evals build longmemeval/passages-full` makes one under `$AMPUP_BENCH_HOME`, and the
adapter serves it with one any-scope `ampup-memory serve ... --local` (`MEMSTORE_SERVE_ANY_SCOPE=1`). Judge those
after the run with `python -m evals judge longmemeval --session <session>` (Codex CLI on a ChatGPT sign-in).

**Mem0 harness:** see `mem0-harness/runs/*/README.md` and `../locomo/README.md`. In short: build the corpus with
`mem0-harness/scripts/lme_corpus.py`, extract it into local stores with `../locomo/scripts/nov24/extract_goal.sh`
and `mem0-harness/goals/longmemeval-v3.json`, serve with `../locomo/scripts/nov24/serve.sh`, start
`../locomo/scripts/claude_api.py`, then `mem0-harness/scripts/run_lme.sh facts <name> --per-type 20 --seed 42`.
Mem0 OSS: `../locomo/scripts/mem0-oss/run.sh longmemeval <name>`.

## Cost and time (as recorded)

- test-1 build: extraction about $0.0026 a session on GPT-5.6 Luna, about $107 for both passes over 20,454
  sessions; load 6.5 min, indexing 76 min, goal-blind pass 77 min, goal pass about the same (GCP n2-standard-32).
  Answers and judging for 4 arms x 399: $12.07. Per answer: `none` $0.026, `goal` $0.0012. Run wall time: about
  10 minutes on spot VMs (not on one machine).
- Haiku session: per answer $0.084 (`none`) to $0.0005-0.0016 (memory arms); judge flat-rate via Codex. Builds:
  `passages-full` $0 and 3.1 h on a laptop; `openviking-full` $32.24.
- Mem0 harness (list prices; calls ran on a Claude Code subscription): Opus answer about $0.18 (v3 memory), $1.37
  (no memory), $0.116 + $0.024 judge (Mem0 OSS); Mem0's Haiku extraction about $32 for 120 questions. Wall time not
  recorded.

## What can't be rerun exactly, and why

- **test-1's ref is outside the original brief.** It ran at a commit kept only on the private repo's
  `archive/ev3-longmemeval-as-run` branch (manifest label `archive-as-run:`). Its adapter, spec, arms and goal are
  here (`asrun_test1.py`, reference only; `longmemeval-test1.yaml`; `evals/arms/longmemeval-test1/`;
  `evals/goals/longmemeval-test1.json`). Its arms named a build kind (`memory`) this harness lacks; they now read the
  same snapshots as `{kind: goal}`, and its in-run judge is `gpt4o_judge.py` after the run.
- **The memory itself.** The build lived in a VM catalog that is gone, and extraction by a model gives different facts
  each time. The engine was the AmpUp Memory engine at `46a0e7c` (and `d449757` for the Haiku session's notes), then
  private: use the nearest public `ampup-memory` release. Its goals were later replaced by schema extract sections
  (`evals/schemas/extract/longmemeval.json`); `evals/goals/*.json` are kept as the record.
- **The Haiku session's learned arms** need the learned notes and OpenViking experiences, which are artifacts and not
  published: `evals/advice/longmemeval/full-1/full.py` and `ampup-curve-1/curve.py` make them again. Its judge needs
  the Codex CLI on a ChatGPT sign-in.
- **The Mem0-harness runs** used `claude -p` on a Claude Code subscription (`claude_api.py`); the AmpUp arm's files
  (`mem0-harness/goals`, `run_lme.sh`, `lme_corpus.py`, the 2026-11-27 notes) come from a private side branch
  (manifest label `locomo-mem0-harness-branch:`), outside the original brief.
- Mentions like "memstore d449757" in comments name commits of the then-private engine.
