# LoCoMo on Mem0's own harness

The scripts that put AmpUp Memory, Mem0 self-hosted and no memory, one at a time, into
[mem0ai/memory-benchmarks](https://github.com/mem0ai/memory-benchmarks) at commit `4b61c5d`, so that only what
`search` returns differs. These run on their own: nothing here needs `harness/common` or `assemble.sh`.
`runs/<run>/README.md` are the four runs' own notes; `.manifest.tsv` lists each file's source and what changed.

## Numbers reproduced

All 1,540 non-adversarial questions (categories 1-4; category 5 excluded, as in Mem0's published 92.5%), scored by
the harness's own LLM judge at top-200 (no memory: top-100000, the whole conversation). Claude Opus 5.5 answers and
judges every arm; Claude Haiku 5.5 extracts.

| Run | Arm | Score |
|---|---|---|
| 2026-11-24-mem0-harness-opus | **ampup-goal-v2**: AmpUp Memory facts, goal v2, k=200 | **92.9%** (1431) |
| | ampup-goal-v1 (grouped facts dropped) | 89.0% (1371) |
| | no-memory: whole conversation in context | 97.8% (1506) |
| 2026-12-01-mem0-oss-opus | mem0-oss: Mem0 self-hosted, same models | 97.5% (1502) |
| 2026-12-01-memstore-v2-rebuilt | ampup-goal-v2-rebuilt (all 272 sessions extracted) | 93.2% (1435) |
| 2026-12-02-memstore-turns | ampup-goal-v3-turns (one episode per turn, bge-small) | 95.9% (1477) |
| | ampup-goal-v3-turns-oai (text-embedding-3-small) | 97.1% (1495) |

The 92.9% is the lowest of AmpUp Memory's runs here except v1, and every AmpUp Memory arm is below Mem0 self-hosted
and below no memory under the same harness and models. Mem0's published 92.5% used GPT-5 to answer and judge, so
comparing with it is across models.

## Dataset and licenses

- LoCoMo, `data/locomo10.json` from [snap-research/locomo](https://github.com/snap-research/locomo): CC BY-NC 4.0
  (non-commercial). Not included here.
- mem0ai/memory-benchmarks: Apache-2.0. `scripts/mem0-oss/memory-benchmarks.patch` is a diff against it.

## Files

| Path | Role | Used by |
|---|---|---|
| `scripts/claude_api.py` | local OpenAI-compatible endpoint answered by `claude -p` (no tools, no MCP, no user/project settings, empty folder, no session saved, AmpUp Memory capture off) | all runs |
| `scripts/run_mem0h.py` | the harness with Mem0's client swapped for AmpUp Memory search (`BENCH_ARM=facts`) or the whole history (`full`); LongMemEval prompt patch | memory and no-memory arms |
| `scripts/run_mem0_oss.py` | the harness, stock Mem0 client, same prompt patch | Mem0 OSS |
| `scripts/locomo_corpus.py`, `locomo_corpus_turns.py` | LoCoMo to AmpUp Memory episodes (per session / per turn) | builds |
| `scripts/nov24/{extract_goal.sh,serve.sh,run_locomo.sh}` | 2026-11-24 build, serve, run | v1, v2, no memory |
| `scripts/mem0-oss/{up.sh,endpoint.sh,run.sh,mem0-config.yaml,memory-benchmarks.patch}` | Mem0 OSS server and run | mem0-oss |
| `scripts/memstore/{env.sh,rebuild.sh,score-v2-rebuilt.sh}` | v2 rebuilt | 2026-12-01 rebuilt |
| `scripts/memstore/{env-oai.sh,rebuild_turns.sh,score-turns.sh}` | per-turn build and scoring (`SCORE_ENV=env-oai.sh` for Mem0's embedder) | 2026-12-02 turns |
| `goals/locomo-v1.json`, `locomo-v2.json`, `locomo-v3-turns.json` | scope schemas set on each scope before extraction | v1, v2, v3-turns |

`score.sh` existed in two versions; they are `score-v2-rebuilt.sh` and `score-turns.sh` (adds `SCORE_ENV`). Identical
files across run folders (`claude_api.py`, `run_mem0h.py`, `locomo_corpus.py`, `env.sh`) are shipped once.

## Work folder

The scripts expect one work folder, `BENCH_DIR`:

```
$BENCH_DIR/
  bench/            claude_api.py run_mem0h.py run_mem0_oss.py           (from scripts/)
  memory-benchmarks/  mem0ai/memory-benchmarks @4b61c5d (+ the patch, for Mem0 OSS)
  ext/memory-benchmarks -> ../memory-benchmarks   (the 2026-11-24 scripts' path)
  venv/             with the harness's requirements.txt and aiohttp
  data/locomo10.json
  memstore/         ampup-memory binary, env.sh, env-oai.sh, rebuild*.sh, goals/, locomo_corpus*.py
  mem0-oss/         up.sh endpoint.sh run.sh mem0-config.yaml          (from scripts/mem0-oss/)
  logs/  runs/
```

The 2026-11-24 scripts (`scripts/nov24/`) read a flat `BENCH_DIR` holding `env.sh`, `ampup-memory`, `bench/`,
`ext/memory-benchmarks` and `locomo-corpus/`: point `BENCH_DIR` at `$BENCH_DIR/memstore` with `bench` and `ext`
linked there, or copy them in. `score-*.sh` start the store's server themselves.

## Environment (names only)

`BENCH_DIR`; `CLAUDE_TOKEN_FILE` (a file holding a Claude Code token from `claude setup-token`; `claude_api.py`
reads it as `CLAUDE_CODE_OAUTH_TOKEN`); `EMBED_KEY_FILE` (a file holding an OpenRouter key, for Mem0's and the
`-oai` arm's embeddings); `MEMSTORE_URL`, `MEMSTORE_SCOPE_MAP`, `BENCH_ARM`, `MODEL`, `TAG`, `SCORE_ENV`;
`AMPUP_MEMORY_*` (the engine's own settings, set in `env.sh`).

## Running each arm against a local `ampup-memory serve --local`

```
python3 -I memstore/locomo_corpus.py data/locomo10.json memstore/locomo-corpus
CLAUDE_TOKEN_FILE=... mem0-oss/endpoint.sh &                   # claude -p endpoint on :18711 (Haiku extracts through it)
cd memstore && ./rebuild.sh store-v2                           # load, schema goals/locomo-v2.json, two extract passes
./score-v2-rebuilt.sh store-v2 18862 ampup-goal-v2             # serve --local any-scope + the facts arm, k=200
python3 -I locomo_corpus_turns.py ../data/locomo10.json locomo-corpus-turns
./rebuild_turns.sh store-turns && ./score-turns.sh store-turns 18863 ampup-goal-v3-turns
SCORE_ENV=env-oai.sh EMBED_KEY_FILE=... ./score-turns.sh store-turns-oai 18864 ampup-goal-v3-turns-oai   # after re-indexing with env-oai.sh
```

No memory: `scripts/nov24/run_locomo.sh full locomo-full` (the endpoint on :18710 for those scripts: start
`claude_api.py --port 18710`). Mem0 OSS: apply the patch, `cp mem0-config.yaml`, `docker compose build`, then
`EMBED_KEY_FILE=... mem0-oss/up.sh` and `mem0-oss/run.sh locomo mem0-oss-locomo --run-id mem0oss-locomo-1`.
`runs/2026-12-01-mem0-oss-opus/README.md` lists the patch's changes to stock Mem0.

## Cost and time (as recorded)

At the list prices `claude -p` reports (the calls ran on a Claude Code subscription): an Opus answer about $0.144
(Mem0 OSS) to $0.171 (v3-turns); the per-turn Haiku build about $7.6 (5,882 calls). Other builds' cost and all wall
times: not recorded. A full 1,540-question arm is 1,540 Opus answers plus 1,540 Opus judge calls.

## What can't be rerun exactly, and why

- **`claude -p` on a subscription:** answers, judging and extraction all went through `claude_api.py`. Rerunning
  needs a Claude Code subscription and is subject to its usage windows (`--stop-at`); models refusing a call fall
  back to `--fallback`, and the log says so.
- **The engine:** the AmpUp Memory engine at commit `a6452ef4`, then private. Use the nearest public `ampup-memory`
  release; extraction by a model gives different facts each run, and the stores are not published.
- **Mem0's server wrapper** was written for a Mem0 branch that no longer exists; the patch moves it to Mem0 `main`
  (the runs used `main@cae3d8c`).
- `claude_api.py` now also sets `AMPUP_MEMORY_CAPTURE=off` and `--no-session-persistence` (not set in the published
  runs): neither changes the model call, they keep a managed AmpUp Memory plugin from recording benchmark calls.
