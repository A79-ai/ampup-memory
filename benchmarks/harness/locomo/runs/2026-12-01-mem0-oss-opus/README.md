> Run notes as written when the run was made, with internal identifiers removed. `harness/...` and `goals/...`
> name the run folder's scripts; in this public tree they are in `harness/locomo/scripts/` and `harness/locomo/goals/` (map in `harness/locomo/README.md`).

# LoCoMo on Mem0's own harness: Mem0 self-hosted with the memstore run's models (2026-12-01)

This runs Mem0 under the same setup as [the memstore run](../2026-11-24-mem0-harness-opus/README.md):
- **The harness:** Mem0's own ([mem0ai/memory-benchmarks](https://github.com/mem0ai/memory-benchmarks) at `4b61c5d`),
  with its own Mem0 client, sampler, prompts, judge and scoring.
- **Answers and judging:** Claude Opus 5.5.
- **Extraction:** Claude Haiku 5.5.
- **Top-k:** 200.
- **Questions:** all 1,540 in categories 1–4.

So only the memory system differs from the memstore arms.

| Arm (Opus 5.5 answers and judges) | Overall | single-hop | multi-hop | temporal | open-domain |
|---|---|---|---|---|---|
| **mem0-oss**: Mem0 self-hosted, Haiku 5.5 extraction | **97.5%** (1502/1540) | 98.1 | 97.5 | 98.8 | 88.5 |
| memstore facts, goal v2 ([2026-11-24](../2026-11-24-mem0-harness-opus/README.md)) | 92.9% (1431/1540) | 94.4 | 95.0 | 88.5 | 88.5 |
| no memory: the whole conversation in context ([2026-11-24](../2026-11-24-mem0-harness-opus/README.md)) | 97.8% (1506/1540) | 98.7 | 98.2 | 96.6 | 92.7 |
| *Mem0, as published (Platform, GPT-5)* | *92.5%* | | | | |

Paired over the same 1,540 questions (bootstrap 95% CI, 2,000 resamples):
- **Mem0 vs memstore v2:** +4.6 points [+3.3, +5.9], 90 better, 19 worse.
- **Mem0 vs no memory:** −0.3 points [−1.0, +0.4], 13 better, 17 worse.

No answer is empty. No call was refused, and none fell back to Sonnet.

## Cost per answer

From the endpoint's log, at the list API prices `claude -p` reports. The calls themselves ran on a Claude Code
subscription.

| | Per answer | Context |
|---|---|---|
| Opus 5.5 answer | about $0.144 | about 16.9k tokens (200 facts) |
| Opus 5.5 judge | about $0.016 | |
| Haiku 5.5 extraction, all of LoCoMo | about $6 in all | one call per turn, 5,882 turns |

## Setup

- **Mem0:** self-hosted Mem0 OSS on Qdrant, from the harness's own `docker compose` (port 8888).
- **Extraction:** Claude Haiku 5.5. It runs through the same `claude -p` endpoint as the answerer
  ([`harness/claude_api.py`](harness/claude_api.py), here on port 18711), set in
  [`harness/mem0-config.yaml`](harness/mem0-config.yaml).
- **Embeddings:** Mem0's default, `text-embedding-3-small`, through OpenRouter.
- **Ingestion:** the harness's own. Each turn is one Mem0 `add`, with the session's date.
- **Mem0 user ids:** one per conversation (`locomo_<i>_mem0oss-locomo-1`).
- **Memories:** 8,967 in all, about 900 per conversation. The memstore v2 store held 6,189 facts.
- **Search:** each question searches its conversation's memories with k = 200. Every question got all 200, a median of 188 characters each.
  Each memory reads as a self-contained sentence, dated by the session it came from.
- **Answer prompt:** the harness's, unchanged. Unlike the LongMemEval prompts, LoCoMo's need no change for Claude.

## What differs from stock Mem0

The harness's server wrapper (`docker/mem0/main.py`) was written for a Mem0 branch that no longer exists. Running it
on current Mem0 took the changes below, all in [`harness/memory-benchmarks.patch`](harness/memory-benchmarks.patch):

1. **Mem0 version:** the harness pins Mem0's `feat/v3-pipeline` branch, which is gone, so the server runs Mem0 `main`
   at `cae3d8c`. This uses Mem0's additive (ADD-only) extraction.
2. **Session dates:**
   - **The problem:** Mem0 OSS refuses `add(timestamp=...)` as a Platform-only feature, and the wrapper dropped the
     harness's timestamp. Every fact was then dated to the day of the run.
   - **The fix:** the wrapper carries the session date through two hooks Mem0 already has. It becomes the
     extraction prompt's Observation Date, which Mem0 uses to resolve "yesterday" and "last month". It also becomes
     the memory's `created_at`.
   - **Effect:** facts come out like "attended an LGBTQ support group on May 1, 2023", as the Platform's
     `timestamp` would give.
3. **Search call:** current Mem0 takes `top_k` and puts the user id inside `filters`. Search keeps Mem0's default
   similarity threshold of 0.1.
4. **Over-long embedding input:** `add` embeds the raw new messages to look up existing memories. A message longer
   than `text-embedding-3-small`'s 8,192 tokens made the API refuse the whole add. Such text is now cut until the
   embedder takes it, and extraction still reads it in full. This came up only in LongMemEval, never in LoCoMo.

## Where memstore loses to Mem0

Memstore v2 misses 90 questions that Mem0 gets right, and the no-memory arm gets 87 of them, so the answers are in
the conversations. For each miss, Claude Sonnet 5.5 compared the two systems' served memories against LoCoMo's
evidence turns ([`gap/served.jsonl`](gap/served.jsonl)). A second pass checked whether the missing fact was anywhere
in memstore's store ([`gap/store.jsonl`](gap/store.jsonl)). For that, the store is the union of every fact served to
any of the conversation's questions: 6,149 of its 6,189 facts.

| Why memstore missed | Questions |
|---|---|
| **The evidence session has no facts at all:** 20 of LoCoMo's 272 sessions came out of memstore's build with none | 49 |
| Detail said in passing, or only in an image caption, never extracted | 13 |
| Fact in the store, but not in the question's top 200 | 15 |
| Fact served, but too terse (detail dropped) | 8 |
| Fact served; the answerer erred | 5 |

Counts are from Sonnet's reading; the dropped-session count is exact.

- **The dropped sessions:**
  - **What's missing:** memstore's v2 store holds no fact dated to 20 sessions, which are 13–37 turns long. Mem0 has
    facts for every session (15–53 per one of those 20).
  - **The effect:** 142 questions draw their evidence from those sessions. Memstore gets 93 of them, Mem0 138.
  - **Without them:** on the other 1,398 questions, memstore scores 95.7% and Mem0 97.6%, a gap of 1.9 points
    instead of 4.6.
  - **Not the endpoint:** its log shows no failed Haiku call during the build.
  - **Likely cause, unconfirmed:** the exhaustive v2 goal made extraction replies long (median 9.6k output
    tokens). Nine replies hit the endpoint's 32k output cap, and a cut-off reply can't be parsed. Re-extracting
    those 20 sessions would confirm it.
- **What's left is coverage, not dates:**
  - **Retrieval:** Mem0's fact sits at a median rank of 3 in the questions memstore misses, and never below 100.
  - **Extraction:** apart from the dropped sessions, Mem0 keeps more of each turn. It extracted 8,967 memories
    against memstore's 6,189, and about 40% more fact text. It also keeps image captions and asides, such as
    "took a short trip last week to Rome", which memstore dropped while keeping the rest of the turn.

## Files

- **`traces/mem0-oss.jsonl.gz`:** one row per question, as the harness wrote it. It holds the question, the gold
  answer, the 200 memories served (`retrieval.search_results`, ranked, with `created_at`), the answer, and the
  judge's verdict and reason (`cutoff_results.top_200`).
- **`harness/`:**
  - `run.sh`: the run.
  - `up.sh`: starts Mem0 with the embedding key.
  - `endpoint.sh` with `claude_api.py`: the `claude -p` endpoint.
  - `run_mem0_oss.py`: the harness with the prompt patch. It imports `patch_lme_prompts` from `run_mem0h.py`,
    which is used for LongMemEval only.
  - `mem0-config.yaml`
  - `memory-benchmarks.patch`: the server changes above.

## Reproduce

```
git clone https://github.com/mem0ai/memory-benchmarks && cd memory-benchmarks && git checkout 4b61c5d
git apply ../harness/memory-benchmarks.patch && cp ../harness/mem0-config.yaml . && docker compose build
EMBED_KEY_FILE=<file with an OpenRouter key> harness/up.sh
CLAUDE_TOKEN_FILE=<file with a Claude Code token> harness/endpoint.sh &
harness/run.sh locomo mem0-oss-locomo --run-id mem0oss-locomo-1 --resume
```

`run.sh` expects the work folder to hold `memory-benchmarks/`, `venv/` (with the harness's `requirements.txt`) and
`bench/` (the `harness/` scripts).

## Caveats

- **Not Mem0's published setup:** the Platform with GPT-5 published 92.5. Here it is Mem0 OSS on current `main` with
  Haiku extraction and Opus answering and judging. The session-date wiring above makes it closer to the Platform
  than stock OSS would be.
- **One run:** one ingestion and one answer per question, as in the memstore run.
