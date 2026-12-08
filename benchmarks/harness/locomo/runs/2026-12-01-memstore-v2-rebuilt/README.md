> Run notes as written when the run was made, with internal identifiers removed. `harness/...` and `goals/...`
> name the run folder's scripts; in this public tree they are in `harness/locomo/scripts/` and `harness/locomo/goals/` (map in `harness/locomo/README.md`).

# LoCoMo: memstore's v2 store rebuilt with no sessions missing (2026-12-01)

The Mem0 comparison ([2026-12-01-mem0-oss-opus](../2026-12-01-mem0-oss-opus/README.md)) found that memstore's
2026-11-24 v2 store held no facts for 20 of LoCoMo's 272 sessions. Those sessions accounted for 49 of the 90
questions memstore missed and Mem0 got right.

Here the v2 store is rebuilt with the same inputs:
- the same memstore build (`a6452ef4`);
- the same corpus, one episode per session;
- the same goal ([`../2026-11-24-mem0-harness-opus/goals/locomo-v2.json`](../2026-11-24-mem0-harness-opus/goals/locomo-v2.json));
- the same two extraction passes with Haiku 5.5.

It is then scored with the same facts arm on Mem0's harness: Opus 5.5 answers and judges, k = 200, all 1,540
questions.

| Arm (Opus 5.5 answers and judges) | Overall | single-hop | multi-hop | temporal | open-domain |
|---|---|---|---|---|---|
| **memstore v2, rebuilt** (all 272 sessions, 6,314 facts) | **93.2%** (1435/1540) | 92.9 | 94.3 | 93.8 | 90.6 |
| memstore v2, 2026-11-24 (20 sessions empty, 6,189 facts) | 92.9% (1431/1540) | 94.4 | 95.0 | 88.5 | 88.5 |
| Mem0 self-hosted (2026-12-01) | 97.5% (1502/1540) | 98.1 | 97.5 | 98.8 | 88.5 |
| no memory (2026-11-24) | 97.8% (1506/1540) | 98.7 | 98.2 | 96.6 | 92.7 |

Paired over the same 1,540 questions (bootstrap 95% CI, 2,000 resamples):
- **Rebuilt vs 2026-11-24:** +0.3 points [−1.3, +1.8], 73 better, 69 worse.
- **Mem0 vs rebuilt:** +4.4 points [+3.2, +5.6], 82 better, 15 worse.

No answer is empty.

## The fix worked where the sessions were missing, and the total barely moved

| Questions | n | v2, 2026-11-24 | v2 rebuilt | Mem0 |
|---|---|---|---|---|
| Evidence in one of the 20 formerly empty sessions | 142 | 65.5% | **95.8%** | 97.2% |
| All others | 1,398 | 95.7% | 92.9% | 97.6% |

On the 142 questions the missing sessions held, the rebuilt store nearly matches Mem0. On the other 1,398 it lost
2.8 points, so the total is flat. That loss comes from the rebuild, not the refilled sessions:
- **Control conversations:** conversations 0, 4 and 9 had no empty session. On their questions, the only change is a
  fresh extraction. They went from 97.4% to 96.7%, from 93.3% to 91.6% and from 96.8% to 89.2%.
- **Not crowding:** the questions the rebuild newly misses aren't flooded with facts from the 20 refilled sessions.
  They hold a median 7% of their top 200 from those sessions, against 10% for other questions in the same
  conversations.
- **Fact counts swing between builds of the same inputs:** conversation 0 has 479 facts against 522, and
  conversation 9 has 585 against 668 (2026-11-24 counts are the facts its traces served, 6,149 of 6,189).

So memstore's v2 extraction varies by up to about 8 points on a conversation from one build to the next. Some of
the per-question change may also be Opus answer variance, which this run can't separate.

## Why the 20 sessions came out empty on 2026-11-24

They were never refused: alone or in the full rebuild, every one extracted on its first try. Each yields 39–106
facts per conversation, about 24 per session.
- **Same requests:** in the rebuild, these sessions' requests were byte-identical to an isolated run's (model-call
  cache hits). So the prompt doesn't depend on the rest of the store.
- **Not the endpoint:** its log shows no failed call during the 2026-11-24 build.
- **Consistent with memstore deferring the episodes:** when the API gives no answer, memstore waits for it and counts
  no try (`src/extract/mod.rs`). It reports this only as "0 failed (retried next run)". An episode deferred in both
  passes of `extract_goal.sh` stays empty, and nothing shows an error. This is the likely mechanism, not a proven
  one.

## What remains of the gap to Mem0

With no session missing, Mem0 still leads by 4.4 points. That is coverage:
- **Per turn against per session:** Mem0 extracts one turn at a time (5,882 calls, 8,967 facts). Memstore extracts one
  session per call (272 calls, 6,314 facts).
- **What gets lost:** the gap analysis in the Mem0 README found details mentioned in passing and image captions
  dropped from turns that were otherwise extracted.
- **Variance:** the build-to-build variance above suggests a one-call-per-session extraction under an exhaustive goal
  is also less stable.

## Cost

| | Per answer | Context |
|---|---|---|
| Opus 5.5 answer | about $0.167 | about 19.8k tokens (200 facts) |
| Opus 5.5 judge | about $0.016 | |
| Haiku 5.5, the whole rebuild | about $1 | 252 calls; 20 came from the cache of the isolated test |

These are list API prices from the endpoint's log. The calls ran on a Claude Code subscription.

## Files

- **`traces/ampup-goal-v2-rebuilt.jsonl.gz`:** one row per question, as the harness wrote it, the same format as the
  2026-11-24 traces.
- **`extract-logs/`:** memstore's output for each conversation's first pass. The second pass found nothing left.
- **`harness/`:**
  - `rebuild.sh`: `extract_goal.sh` again, keeping the logs.
  - `score.sh`: serve the store and run the facts arm. It checks that the port is free and that its own server
    answers.
  - `env.sh`
  - `locomo_corpus.py`

  The client swap, `run_mem0h.py`, and the endpoint, `claude_api.py`, are in
  [`../2026-12-01-mem0-oss-opus/harness/`](../2026-12-01-mem0-oss-opus/harness/).

## Caveats

- **Two builds:** the variance estimate rests on one build against one other. A third build would put a range on it.
- **A first scoring attempt was discarded:** it reached a server left on the port by an earlier session. It ran
  about a minute, was stopped, and its output was deleted before anything was read from it.
