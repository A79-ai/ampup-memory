> Run notes as written when the run was made, with internal identifiers removed. `harness/...` and `goals/...`
> name the run folder's scripts; in this public tree they are in `harness/locomo/scripts/` and `harness/locomo/goals/` (map in `harness/locomo/README.md`).

# LoCoMo: memstore with one episode per turn, as Mem0 ingests (2026-12-02)

**Summary:** with one episode per turn and Mem0's embedder, memstore scores **97.1%**, against Mem0's 97.5%
(−0.5 [−1.2, +0.3]). With per-turn episodes and memstore's local embedder it scored 95.9%, and the per-session
rebuild 93.2%.

The rebuilt v2 store ([2026-12-01-memstore-v2-rebuilt](../2026-12-01-memstore-v2-rebuilt/README.md)) left Mem0
4.4 points ahead. Its gap analysis put most of the rest on coverage: memstore extracted a whole session per call and
dropped details that came up in passing, while Mem0 extracts one turn per call.

This run gives memstore the same unit as Mem0:
- **One episode per turn.** Each turn's episode also carries up to 10 earlier turns of its session, under a header
  marking them as context. That copies Mem0, which extracts each turn with the conversation's last 10 messages
  beside it.
- **Goal v3-turns** ([`goals/locomo-v3-turns.json`](goals/locomo-v3-turns.json)). This is goal v2 with one new
  rule: take facts only from the new message, and use the earlier lines just to resolve who "she" or "that" is.
- **Extract until nothing is left.** The build reruns extraction on each conversation until a pass reads no episode.
  The 2026-11-24 build ran a fixed two passes, and an episode memstore deferred in both stayed empty.

Everything else is as before:
- **memstore:** the same build (`a6452ef4`), extracting with Haiku 5.5.
- **Scoring:** the same facts arm on Mem0's harness, with Opus 5.5 answering and judging, k = 200, all 1,540 questions.

| Arm (Opus 5.5 answers and judges) | Overall | single-hop | multi-hop | temporal | open-domain |
|---|---|---|---|---|---|
| **memstore, one episode per turn** (12,803 facts) | **95.9%** (1477/1540) | 97.1 | 96.1 | 95.0 | 87.5 |
| memstore v2 rebuilt, one per session (6,314 facts) | 93.2% (1435/1540) | 92.9 | 94.3 | 93.8 | 90.6 |
| memstore v2, 2026-11-24 (20 sessions empty) | 92.9% (1431/1540) | 94.4 | 95.0 | 88.5 | 88.5 |
| Mem0 self-hosted (8,967 memories) | 97.5% (1502/1540) | 98.1 | 97.5 | 98.8 | 88.5 |
| no memory: the whole conversation in context | 97.8% (1506/1540) | 98.7 | 98.2 | 96.6 | 92.7 |

Paired over the same 1,540 questions (bootstrap 95% CI, 2,000 resamples):

| Per turn against | Difference | Per turn better | Per turn worse |
|---|---|---|---|
| v2 rebuilt | **+2.7** [+1.4, +4.0] | 70 | 28 |
| v2, 2026-11-24 | +3.0 [+1.7, +4.3] | 76 | 30 |
| Mem0 | **−1.6** [−2.6, −0.6] | 18 | 43 |
| no memory | −1.9 [−2.8, −1.0] | 12 | 41 |

No answer is empty. Thirteen questions got fewer than 200 facts from search, as few as 5.

## With Mem0's embedder: 97.1%

memstore searched with a small local embedder, `bge-small-en-v1.5` (384 dims), while Mem0 used OpenAI's
`text-embedding-3-small`. Here the same per-turn store is re-indexed with `text-embedding-3-small` through OpenRouter
(1,536 dims) and scored again. The facts are the same 12,803, and the answering and judging are unchanged, so the
embedder is the only difference.

| Arm (Opus 5.5 answers and judges) | Overall | single-hop | multi-hop | temporal | open-domain |
|---|---|---|---|---|---|
| **memstore per turn, `text-embedding-3-small`** | **97.1%** (1495/1540) | 97.9 | 98.2 | 96.6 | 88.5 |
| memstore per turn, `bge-small` | 95.9% (1477/1540) | 97.1 | 96.1 | 95.0 | 87.5 |
| Mem0 self-hosted (`text-embedding-3-small`) | 97.5% (1502/1540) | 98.1 | 97.5 | 98.8 | 88.5 |
| no memory | 97.8% (1506/1540) | 98.7 | 98.2 | 96.6 | 92.7 |

Paired over the same 1,540 questions (bootstrap 95% CI, 2,000 resamples):

| `text-embedding-3-small` against | Difference | Better | Worse |
|---|---|---|---|
| the same store with `bge-small` | **+1.2** [+0.4, +1.9] | 28 | 10 |
| Mem0 | **−0.5** [−1.2, +0.3] | 16 | 23 |
| v2 rebuilt, one episode per session | +3.9 [+2.7, +5.1] | 76 | 16 |
| no memory | −0.7 [−1.5, −0.1] | 11 | 22 |

- **The embedder accounted for most of what was left:** with the embedder Mem0 uses, memstore comes within 0.5
  points of Mem0, and the difference is within the noise.
- **Temporal:** 310 of 321, against Mem0's 317. Of the 13 temporal questions Mem0 got and bge-small memstore
  missed, 6 are now right. That includes the Rio de Janeiro trip, the dogs' indoor area and the Banff questions,
  whose facts were in the store but weren't served before. Mem0 still gets 9 that memstore misses, and memstore
  gets 2 that Mem0 misses.
- **Every question got all 200 facts.** No answer is empty, and no call fell back to Sonnet.
- **Cost:** an Opus answer cost about $0.169 (about 20.1k tokens). Embedding the 12,803 facts and the 1,540 queries
  went on the OpenRouter embedding key; its cost wasn't logged separately, and at list price it is a few cents.

**Where it ran.** The store was re-indexed and served on the laptop, with the embedding model Mem0 uses
([`harness/env-oai.sh`](harness/env-oai.sh); `SCORE_ENV=env-oai.sh harness/score.sh store-turns-oai 18864 ...`).

## What changed with one episode per turn (`bge-small`)

- **Mem0's lead shrank:** extracting one turn at a time closed about two thirds of the gap, from 4.4 points to 1.6.
  Mem0 is still ahead, and its lead is outside the noise.
- **Single-hop gained most:** up 4.2 points over the rebuild, to within a point of Mem0. Single-hop questions ask
  about one detail of one turn, which is what per-session extraction dropped.
- **Open-domain fell:** down 3.1 points to 87.5, about a point below Mem0's 88.5. There are only 96 open-domain
  questions, so that is 3 of them.
- **Temporal trails Mem0:** 95.0 against 98.8. That is the largest per-category gap left.
- **More facts than Mem0:** 12,803, against Mem0's 8,967. Some are filler, such as "Melanie asked Caroline what
  the group has done for her; no answer is recorded", which takes up places in the top 200.
- **The build was clean:** every one of the 5,882 turns was read on the first pass. None was deferred or failed,
  and the second pass found nothing on every conversation. Per-conversation counts are in
  [`extract-logs/summary.txt`](extract-logs/summary.txt).

## What memstore's code still drops

memstore's validator dropped 191 facts in this build. In the per-session rebuild it dropped 487.

| Reason | Per turn | Per session (rebuild) |
|---|---|---|
| `ambiguous_subject` | 181 | 478 |
| `no_quote_reworded` | 4 | 9 |
| `no_quote_short` | 4 | |
| `unknown_type` | 2 | |

`ambiguous_subject` drops come from memstore's statement pass (`note` and `commitment` facts). That pass never uses
the goal's default type. A subject written as a bare name, such as "Maria", fits several built-in types, so the fact
is dropped even though it names its subject plainly. The check is at `src/extract/goals.rs:973` (the AmpUp Memory engine
at `a6452ef4`, then private). This run doesn't change memstore's code, so these facts are still lost here.

## Cost

| | Per answer | Context |
|---|---|---|
| Opus 5.5 answer | about $0.171 | about 20.3k tokens (200 facts) |
| Opus 5.5 judge | about $0.016 | |
| Haiku 5.5, the whole per-turn build | about $7.6 in all | 5,882 calls, about 3.4k input tokens each |

The per-session rebuild cost about $1 to extract, and Mem0 about $6. These are list API prices from the endpoint's
log. The calls ran on a Claude Code subscription, and none fell back to Sonnet.

## Files

- **`traces/ampup-goal-v3-turns.jsonl.gz`:** one row per question, as the harness wrote it, the same format as the
  earlier memstore traces. This is the `bge-small` run.
- **`traces/ampup-goal-v3-turns-oai.jsonl.gz`:** the same, for the `text-embedding-3-small` run.
- **`goals/locomo-v3-turns.json`:** the goal.
- **`extract-logs/`:**
  - `summary.txt`: each conversation's first-pass line.
  - The full first-pass logs, gzipped, with every dropped fact.
- **`harness/`:**
  - `locomo_corpus_turns.py`: builds the per-turn corpus. It needs `locomo_corpus.py` beside it.
  - `rebuild_turns.sh`: loads the corpus, sets the goal, and extracts until a pass reads nothing, 32 calls at a time.
  - `score.sh`: serves the store and runs the facts arm. It checks that the port is free and that its own server
    answers.
  - `env.sh`, and `env-oai.sh`, which switches the embeddings to `text-embedding-3-small` through OpenRouter. To
    re-index a store with it, run `ampup-memory index <scope> --local <store>` for each scope.

  The client swap, `run_mem0h.py`, and the endpoint, `claude_api.py`, are in
  [`../2026-12-01-mem0-oss-opus/harness/`](../2026-12-01-mem0-oss-opus/harness/).

## Reproduce

```
python3 -I harness/locomo_corpus_turns.py locomo10.json locomo-corpus-turns
harness/rebuild_turns.sh store-turns
harness/score.sh store-turns 18862 ampup-goal-v3-turns
```

## Caveats

- **One build, one answer per question.** The rebuild showed memstore's per-session builds varying by up to about 8
  points on a conversation. This run doesn't measure whether per-turn builds vary less.
- **The goal changed with the unit.** v3-turns adds the context rule and asks for 0–10 facts per message instead of
  30–80 per session. That is the least change a per-turn episode needs, but it means the unit and the goal changed
  together.
