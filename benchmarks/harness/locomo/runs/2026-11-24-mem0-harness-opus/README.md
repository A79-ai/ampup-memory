> Run notes as written when the run was made, with internal identifiers removed. `harness/...` and `goals/...`
> name the run folder's scripts; in this public tree they are in `harness/locomo/scripts/` and `harness/locomo/goals/` (map in `harness/locomo/README.md`).

# LoCoMo on Mem0's own harness: memstore facts vs no memory, Opus 5.5 (2026-11-24)

Mem0 publishes **92.5%** on LoCoMo from its own harness ([mem0ai/memory-benchmarks](https://github.com/mem0ai/memory-benchmarks)):
GPT-5 answers and judges, top-200 memories, the 1,540 non-adversarial questions. This runs that harness unchanged
with Mem0 swapped out for memstore, so only what `search` returns differs.

| Arm | Overall | single-hop | multi-hop | temporal | open-domain |
|---|---|---|---|---|---|
| **ampup-goal-v2**: memstore facts, goal v2 | **92.9%** (1431/1540) | 94.4 | 95.0 | 88.5 | 88.5 |
| ampup-goal-v1: memstore facts, goal v1, grouped facts dropped | 89.0% (1371/1540) | 86.7 | 96.1 | 89.1 | 88.5 |
| no-memory: the whole conversation in context | 97.8% (1506/1540) | 98.7 | 98.2 | 96.6 | 92.7 |
| *Mem0, as published (GPT-5)* | *92.5%* | | | | |

Paired over the same 1,540 questions (bootstrap 95% CI, 2,000 resamples):
- **v2 vs v1:** +3.9 points [+2.1, +5.6], 128 better, 68 worse.
- **v2 vs no memory:** −4.9 points [−6.2, −3.6], 18 better, 93 worse.

No arm has an empty answer.

## Setup

- **Questions:** LoCoMo's `locomo10.json`, all 1,540 questions in categories 1–4, with the harness's own sampler,
  prompts, judge and scoring.
- **Answerer and judge:** Claude Opus 5.5 for every arm, through `claude -p` on a Claude Code subscription
  ([`harness/claude_api.py`](harness/claude_api.py)). This is a local OpenAI-compatible endpoint, so the harness runs
  with `--provider openai` and needs no code changes.
  - Each call runs in an empty folder, with no tools, one turn, and no settings or MCP.
  - A safety refusal is asked again of Sonnet 5.5. It is never returned as an answer.
  - A usage-limit reply is never recorded as an answer.
- **Top-k:** 200 memories, as in Mem0's run.
- **memstore:** the AmpUp Memory engine at commit `a6452ef4` (then private; use the nearest public ampup-memory
  release), a release build.
  - **Stores:** one local store per arm and one team scope per conversation (`team:locomo_c<i>`).
  - **Sessions:** each session is one episode, with Mem0's speaker text and image captions
    ([`harness/locomo_corpus.py`](harness/locomo_corpus.py)).
  - **Extraction:** Claude Haiku 5.5, memstore's default, through the same endpoint, under a goal: a scope schema
    whose `extract` section selects the `locomo:` sources ([`goals/`](goals/)).
  - **Embeddings:** local.
- **The facts arms:** [`harness/run_mem0h.py`](harness/run_mem0h.py) replaces the harness's `Mem0Client` and sends
  each question to `POST /search?scope=team:locomo_c<i>` with k = 200.
  - **What each memory reads:** "entity — predicate: value (said: "quote")", dated by the session it came from.
  - **Facts only:** no passages, source excerpts or session text.
- **No memory:** the same client returns one entry per session, holding that session's full text, dated, in
  order. The answer prompt is the same.

## What changed from v1 to v2

The two changes landed together, so the +3.9 points belongs to both:

1. **The goal** ([`goals/locomo-v1.json`](goals/locomo-v1.json) → [`goals/locomo-v2.json`](goals/locomo-v2.json)).
   - **What it adds:** be exhaustive, one fact per listed item, personal details mentioned in passing, and
     durations as said. `facts_per_episode` goes from 40 to 120.
   - **Effect:** 4,305 facts became 6,189, about 23 per session.
   - **The cap wasn't binding:** in both versions no session came near it.
2. **The client reads grouped facts.** At this commit, a search hit carries the facts that corroborate or neighbour
   it under `facts`.
   - **v1:** the client sent only each hit's top fact, so the answerer saw about a third of what search returned.
   - **v2:** each grouped fact is a memory of its own, in rank order, up to 200 in all.

On a random 42-question LongMemEval sample, measured apart, each change alone gave +1 question (35 → 36), and both
together +3 (35 → 38).

## Files

- **`traces/<arm>.jsonl.gz`:** one row per question, as the harness wrote it: the question, the gold answer, the
  memories served (`retrieval.search_results`, ranked), the answer, and the judge's verdict and reason
  (`cutoff_results.top_200`).
  - **The no-memory arm:** its context is the whole conversation, so the session text isn't repeated per question.
- **`harness/`:** the scripts that ran it:
  - `run_locomo.sh` with `serve.sh` and `extract_goal.sh` (`BENCH_DIR` is the work folder: the corpus, stores, venv
    and the harness checkout under `ext/memory-benchmarks`);
  - `run_mem0h.py`, the client swap;
  - `claude_api.py`, the `claude -p` endpoint.
- **`goals/`:** the two scope schemas.

## Reproduce

```
python3 harness/locomo_corpus.py data/locomo10.json locomo-corpus      # one episode per session
harness/extract_goal.sh locomo-corpus store-locomo-v2 goals/locomo-v2.json
harness/serve.sh store-locomo-v2 18803 &
CLAUDE_CODE_OAUTH_TOKEN=... python3 -I harness/claude_api.py --port 18710 --workers 24 --log calls.jsonl &
TAG=-v2 MEMSTORE_URL=http://127.0.0.1:18803 harness/run_locomo.sh facts locomo-v2        # BENCH_ARM=facts
harness/run_locomo.sh full locomo-full                                                  # no memory
```

## Caveats

- **Not Mem0's models:** Opus answers and judges here, not GPT-5, so the 92.5 comparison is across models. Our
  no-memory arm runs on the same model as our memory arms.
- **Mem0 not reproduced:** Mem0's 92.5 is as published.
- **No-memory run in two parts:** it was interrupted at 716 questions and resumed (`--resume`, run `afc43b24`).
  - Rows that had come back empty during the interruption were removed and asked again.
  - Every answer and verdict in it came from Opus 5.5.
