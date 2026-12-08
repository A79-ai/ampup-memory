> Run notes as written when the run was made, with internal identifiers removed. `harness/...` and `goals/...`
> name the run folder's scripts; in this public tree they are in `harness/longmemeval-s/mem0-harness/` and `harness/locomo/scripts/` (map in `harness/longmemeval-s/README.md`).

# LongMemEval on Mem0's own harness: Mem0 self-hosted with the memstore run's models (2026-12-01)

This runs Mem0 under the same setup as the memstore run of 2026-11-27 ([2026-11-27-mem0-harness-opus](../2026-11-27-mem0-harness-opus/README.md),
kept on a side branch of the private repo):
- **The harness:** Mem0's own.
- **Answers and judging:** Claude Opus 5.5.
- **Extraction:** Claude Haiku 5.5.
- **Top-k:** 200.
- **Questions:** the same 120, 20 per type, from the harness's sampler (`--per-type 20 --seed 42`). The question ids
  match the memstore run's exactly.

| Arm (Opus 5.5 answers and judges) | Overall | knowledge-update | multi-session | single-session-assistant | single-session-preference | single-session-user | temporal-reasoning |
|---|---|---|---|---|---|---|---|
| **mem0-oss**: Mem0 self-hosted, Haiku 5.5 extraction | **95.8%** (115/120) | 100 | 85 | 95 | 100 | 95 | 100 |
| memstore facts, goal v3 (2026-11-27) | 89.2% (107/120) | 100 | 65 | 95 | 100 | 95 | 80 |
| no memory: the whole history in context (2026-11-27) | 96.7% (116/120) | 100 | 85 | 100 | 100 | 95 | 100 |
| *Mem0, as published (Platform, GPT-5, all 500)* | *94.4%* | | | | | | |

Paired over the same 120 questions (bootstrap 95% CI, 2,000 resamples):
- **Mem0 vs memstore v3:** +6.7 points [+1.7, +11.7], 9 better, 1 worse. Of memstore's misses that Mem0 gets right,
  5 are multi-session (totals across sessions) and 4 are temporal-reasoning (ordering events).
- **Mem0 vs no memory:** −0.8 points [−5.0, +3.3], 3 better, 4 worse.

Mem0 misses 3 multi-session questions, 1 single-session-assistant and 1 single-session-user. No answer is empty.

## Cost per answer

From the endpoint's log, at the list API prices `claude -p` reports. The calls themselves ran on a Claude Code
subscription.

| | Per answer | Context |
|---|---|---|
| Opus 5.5 answer | about $0.116 | about 14.2k tokens |
| Opus 5.5 judge | about $0.024 | |
| Haiku 5.5 extraction, all 120 questions | about $32 in all | one call per user/assistant pair, about 30,000 pairs |

## Setup

The setup is the same as [the LoCoMo run](../../../../locomo/runs/2026-12-01-mem0-oss-opus/README.md), with the same server,
config, endpoint and scripts. The README there lists the changes to stock Mem0. Differences here:
- **Ingestion:** the harness's own. Each user/assistant pair is one Mem0 `add`, dated by its session.
- **Mem0 user ids:** one per question (`longmemeval_<id>_mem0oss-lme-1`).
- **Answer and judge prompts:** these carry the same one change as in the memstore run. Claude refuses the
  `<mem_thinking>`/`<judge_thinking>` tags, so those steps are worked through in the model's own thinking
  (`patch_lme_prompts`).
- **Memories served:** 113 questions got all 200 memories. 7 got fewer, down to 84, because Mem0's search keeps its
  default similarity threshold of 0.1.

## What happened during the run

- **One over-long message:**
  - **What happened:** question `2e6d26dc` has a 41,855-character user message, longer than
    `text-embedding-3-small` takes. Its add was refused 5 times, and the harness moved on.
  - **The fix:** the server was patched to cut over-long embedding input (change 4 in the LoCoMo README). That one
    pair was then re-added by hand with its session date, before the question was answered. Haiku extracted 13 facts
    from it. It went in a few pairs out of order.
- **Docker stopped:**
  - **What happened:** OrbStack's Docker VM stopped by itself at about 103 of 120 questions, and the harness exited.
    Qdrant's data survived (97,153 memories).
  - **The resume:** the harness resumed from its checkpoints (`--resume`, same run id). Adds that were in flight were
    sent again. One that had reached the server before the stop can be stored twice, in the 16 questions that were
    mid-ingest then.
- **One extraction call fell back:** Haiku refused one extraction call as a safety matter, and Sonnet 5.5 answered
  it. No answer or verdict came from a fallback.
- **Parallelism:** the first 32 questions ingested 8 at a time, the rest 24 at a time. Each question has its own
  Mem0 user, so this changes speed, not results.

## Files

- **`traces/mem0-oss.jsonl.gz`:** one row per question, as the harness wrote it. It holds the question, the gold
  answer, the memories served (`retrieval.search_results`, ranked, with `created_at`), the answer, and the judge's
  verdict (`cutoff_results.top_200`).
- **Scripts:** the same as LoCoMo's, in
  [`harness/locomo/scripts/`](../../../../locomo/scripts/).
  Run it with `run.sh longmemeval mem0-oss-lme --run-id mem0oss-lme-1 --resume`.

## Caveats

- **A sample:** these are 120 questions. Mem0's published 94.4 is over all 500.
- **Not Mem0's published setup:** see the LoCoMo README.
