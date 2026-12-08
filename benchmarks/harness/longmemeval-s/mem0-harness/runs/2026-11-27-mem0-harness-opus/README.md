> Run notes as written when the run was made, with internal identifiers removed. `harness/...` and `goals/...`
> name the run folder's scripts; in this public tree they are in `harness/longmemeval-s/mem0-harness/` and `harness/locomo/scripts/` (map in `harness/longmemeval-s/README.md`).

# LongMemEval on Mem0's own harness: memstore facts vs no memory, Opus 5.5 (2026-11-27)

Mem0 publishes **94.4%** on LongMemEval from its own harness
([mem0ai/memory-benchmarks](https://github.com/mem0ai/memory-benchmarks)).
- **Mem0's setup:** GPT-5 answers and judges, with top-200 memories, on LongMemEval-S.
- **This run:** the same harness with Mem0 swapped out for memstore, so only what `search` returns differs. It covers
  120 questions, 20 per type, drawn by the harness's own sampler (`--per-type 20 --seed 42`).

| Arm | Overall | knowledge-update | multi-session | single-session-assistant | single-session-preference | single-session-user | temporal-reasoning |
|---|---|---|---|---|---|---|---|
| **ampup-goal-v3**: memstore facts, goal v3 | **89.2%** (107/120) | 100 | 65 | 95 | 100 | 95 | 80 |
| ampup-goal-v1: memstore facts, goal v1, grouped facts dropped | 72.5% (87/120) | 75 | 75 | 50 | 95 | 65 | 75 |
| no-memory: the whole history in context | 96.7% (116/120) | 100 | 85 | 100 | 100 | 95 | 100 |
| *Mem0, as published (GPT-5, all 500)* | *94.4%* | | | | | | |

Paired over the same 120 questions (bootstrap 95% CI, 2,000 resamples):
- **v3 vs v1:** +16.7 points [+7.5, +25.8], 27 better, 7 worse.
- **v3 vs no memory:** −7.5 points [−14.2, −1.7], 3 better, 12 worse.

No arm has an empty answer.

## Cost per answer

Opus 5.5 answering, at list API prices, from the endpoint's own log:

| Arm | Context per answer | Cost per answer |
|---|---|---|
| v3 memory | about 22k tokens | about $0.18 |
| No memory | about 171k tokens | about $1.37 |

Memory costs about 87% less per answer. Prompt caching is not modelled.

Extraction (Claude Haiku 5.5) is paid once per session, not per question.

## Setup

The setup is the same as [the LoCoMo run](../../../../locomo/runs/2026-11-24-mem0-harness-opus/README.md), with these differences:
- **Corpus:** each session of a question's haystack is one episode, in one team scope per question (`team:q_<id>`)
  ([`scripts/lme_corpus.py`](../../scripts/lme_corpus.py)).
- **Stores:** the 120 scopes, split across four local stores and served side by side (`MEMSTORE_SCOPE_MAP`).
- **Prompts:** one change to Mem0's LongMemEval prompts. Claude refuses the answer prompt's `<mem_thinking>` tags
  and the judge prompt's `<judge_thinking>` tags as reasoning extraction. Here the same steps are worked through in the
  model's own thinking and only the answer is written. Every other word is Mem0's (`patch_lme_prompts` in
  [`run_mem0h.py`](../../../../locomo/scripts/run_mem0h.py)).

## What changed from v1 to v2 to v3

- **v2:** the goal's wording asks for exhaustive extraction: one fact per listed item, and details mentioned in
  passing. `facts_per_episode` goes from 40 to 120.
- **v3** adds three things to v2:
  - **Dates:** events are dated to when they happened, not to the session that mentions them.
  - **Amounts:** every amount and count is recorded with its date and purpose.
  - **Whose fact:** each fact says whose it is, separating what the user did or plans from what the assistant only
    suggested.
- **The client reads grouped facts** (see the LoCoMo README). v1's run dropped them.

## Where v3 still misses

All 13 misses, except one that the no-memory arm misses too:
- **Totals across sessions (7):** art events, dinner parties, citrus fruits, fish in two tanks, the two novels' page
  count, the grandma's age gap, and comparing discounts.
- **Ordering events (4):** the airline order, who was met first, and the wedding against the engagement party.
- **The music:** what the user started listening to last Friday.
- **A song's notes:** the assistant's notes for a song.

## Files

- **`traces/<arm>.jsonl.gz`:** one row per question, as the harness wrote it.
  - **Each row holds:** the question, the gold answer, the memories served (`retrieval.search_results`, ranked), the
    answer, and the judge's verdict.
  - **The no-memory arm:** its context is the whole history, so the history isn't repeated per question.
- **`harness/`:** the scripts that ran it. `run_lme.sh` takes `BENCH_DIR`, as in the LoCoMo run.
- **`goals/`:** the v1 and v3 scope schemas.

## Caveats

- **Not Mem0's models:** Opus 5.5 answers and judges here, not GPT-5, so the comparison with 94.4 is across models.
  The no-memory arm runs on the same model as the memory arms.
- **A sample, not all 500:** these are 120 questions. Mem0's 94.4 is over all 500.
- **One session missing:** in v3, one session of one question (`b29f3365`) failed extraction twice. That question
  is answered correctly.
