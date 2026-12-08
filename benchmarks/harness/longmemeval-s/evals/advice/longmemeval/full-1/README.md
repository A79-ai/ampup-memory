# full-1: LongMemEval's learned arms and stores at full size

The full-size LongMemEval run: the mini's arms rerun on all
399 sealed test questions (`--size full`) instead of the 120-question mini. **Results:**
[`results/longmemeval/2026-10-22-full-lme-arms`](../../../../results/longmemeval/2026-10-22-full-lme-arms/README.md).

Every learned arm serves one file per question, and the mini made files only for its 120. Each search arm reads a
store, and the mini's stores hold only the mini's 120 histories. This folder makes what the other 279 sealed questions
need, **exactly as the mini's were made**, and copies the mini's 120 files byte for byte (never made again).
[`full.py`](full.py) does every step; `check` and `contexts` check the result. [`analyze.py`](analyze.py) makes the
session's tables.

## What each arm serves

| Arm (full) | The mini's arm | Advice folder (399 files) | sha256 | No advice | Search build |
|---|---|---|---|---|---|
| `ampup-goal-notes` | `ampup-goal-notes-full` (curve session) | `full-1/goal/notes` | `0df97feb…` | 313 (96 mini + 217 new) | `longmemeval/passages-full` |
| `ampup-nogoal-notes` | `ampup-nogoal-notes-full` | `full-1/nogoal/notes` | `2a7d5211…` | 101 (36 + 65) | `longmemeval/passages-full` |
| `ampup-notes-k0` | `ampup-notes-k0` | `full-1/k0/notes` | `27b1ddb1…` | 399 | `longmemeval/passages-full` |
| `openviking-learned` | `openviking-learned` (ovruns-advice session) | `evals/builds/longmemeval/learned/served-full` | `bac76494…` | 0 | `longmemeval/openviking-full` |
| `openviking` | `openviking` (mini-lme-2) | none | | | `longmemeval/openviking-full` |
| `none` | `none` | none (the whole history) | | | none |

The private repo pinned each folder by its sha256 in a test (not published) and checked that the mini's 120 files are the mini's own. The advice folders themselves are learned artifacts and are not published: `full.py` makes them again.

### The AmpUp notes (`goal`, `nogoal`)

The mini's notes are cut from `ampup-<goal>-1/served-repaired`: what the AmpUp Memory engine at d449757 (then private; use the nearest public release) routed each mini question to on
the goal's batch-learned store (all 101 dev practice runs, learned once). For the 279 new questions, `full.py`:

1. **restore**: that same store from its archive (`${AMPUP_BENCH_HOME}/lme/lib-longmemeval.fold1.tgz`, sha256
   `bb5105c7…`; `lib-neutral.fold1.tgz`, `fadd2934…`), relocated to its own path with
   `evals/advice/relocate_store.py` (`${AMPUP_BENCH_HOME}/flm/lme-goal-f-b677` and `…/lme-no-f944`). Nothing is
   learned or compiled again. The neutral store's two org passage-index files still name its old path; routing
   with `MEMSTORE_ADVICE_EVIDENCE=0` doesn't read them.
2. **route**: POST /advice with the question's text, as `ampup-curve-1/curve.py` routed the mini's: Haiku 5.5,
   `MEMSTORE_ADVICE_EVIDENCE=0`, the router's shortened keys repaired inline (`evals/advice/route_repair.py`). The
   router was called through **`claude -p`** (`evals/claude_shim.py`, port 9940, the same model by OpenRouter's name)
   instead of OpenRouter, as that run.s plan asked. A call that failed would have stopped the step; none did.
3. **scan**: the table's leak rule (`advice_runs.py scan --redact`) on the new questions' served files: a
   non-number match of the expected answer is replaced by `[…]`; numbers are left (`<goal>/leaks.json`: none left;
   goal redacted 8 files, nogoal 1).
4. **notes**: the mini's 120 notes copied from `ampup-curve-1/<goal>/full/notes`; each new question's served answer
   cut to its note (`curve.py cut_note`, split.py's rule: the text before the first `## Procedure:`; a situation
   with no note gives "No advice for this kind of question.").

| Goal | Questions | Routed to a situation | Router said none / unmatched reply | Repaired | Got a note |
|---|---|---|---|---|---|
| `longmemeval`, mini (OpenRouter) | 120 | 120 | 0 / 0 | 0 | 24 |
| `longmemeval`, new 279 (`claude -p`) | 279 | 278 | 0 / 1 | 2 | 62 (count or total items 45, latest value of a changed fact 17) |
| `neutral`, mini (OpenRouter) | 120 | 111 | 9 / 0 | 16 | 84 |
| `neutral`, new 279 (`claude -p`) | 279 | 231 | 35 / 13 | 25 | 214 (count distinct items 118, compute a total 96) |

**One difference from the mini:** through `claude -p`, Haiku answered in prose more often. Under the neutral goal 35
replies said no line fits (9 of the mini's 120 did) and 13 more were sentences the repair couldn't match to a key
(the mini had none). Of those 13, one (`0bb5a684`) named a noted situation in words ("Counting and totaling across
conversations: Count distinct items…") and so got no note. All the others would get no note anyway: they named no
situation, or one with no note. The rule is the mini's, unchanged; the router's endpoint is the only difference.

Each goal's 279 routes made 279 shim calls (the 4 others are the probe): **562 calls, $0.87 API-equivalent** (4.21M
input tokens, all cache writes, 66k output), billed to the subscription, nothing to OpenRouter. The 7-day window went
from 0.67 to 0.68.

### k0

memstore's no-advice answer, "No advice for this kind of question.", for all 399 questions: the mini's 120 files are
the curve's `k0/notes`.

### OpenViking-learned

Each new question's file made as `openviking_learned_tau2_lme.py render` made the mini's 120: OpenViking's `find` over
the learned build's account (`longmemeval/openviking-learned`, archive `ws-16e9e977`, served read-only) with the
question's text, the 21 experiences ranked, the best whole ones within the same 35,509-character budget, then the
same leak scan (`learned/leaks-full.json`: 2 files had "yes" redacted, 2 numbers left, none left otherwise). Every new
question was shown all 21 experiences (median 34,523 characters, as in the mini). The only model calls were the
query embeddings, on OpenRouter (under $0.01). `learned/served-full.json` records each file's query sha256 and ranking.

## The stores

**`longmemeval/passages-full`** (build `5229b3e858403723`, $0): the AmpUp arms' passage search over all 399 sealed
questions' histories (19,025 sessions), each in its own team scope, indexed by the AmpUp Memory engine at d449757 with local bge-small
embeddings and no fact extraction (the AmpUp arms read only `find: passages`). The mini read `longmemeval/goal-blind`,
which holds only the 120 mini scopes (and facts the arms never read). A probe on 3 mini questions gave byte-identical
passage hits from a fresh no-extraction store, so the full store was made fresh (3.1 hours on the laptop, 6 scopes at
a time; archive 458,477,098 bytes, sha256 `f1c9c5d5…`, kept at
`${EVALS_DURABLE_URL}/longmemeval/memstore-local/`), and `contexts` checked it on every
mini question.

**`longmemeval/openviking-full`** (build `01b2a836d31e77b7`, archive `ws-986ef49e`, $32.24): the mini build's
workspace (`ws-9b4505f6`, its 120 collections untouched) with the 279 new questions' collections ingested the same
way, through OpenRouter: 40,986 Haiku 5.5 summary calls ($31.36) and 54,622 text-embedding-3-small calls ($0.87), all
answered 200, about $0.116 a question (the mini's was $0.115). Two items failed inside OpenViking's queues while their
imports still reported success: one embedding timed out (`852ce960`) and one folder overview came back "not generated"
when OpenRouter disconnected (`ef66a6e5`). Both collections were removed and imported again ($0.22, included above),
and no "not generated" summary is left. OpenViking's summaries were not sent through `claude -p`: at about 10 s a call
on the shim's 4 workers, ~41,000 calls would take more than a day and run past the 7-day window's 0.70 stop. The
spec's `made_with` has the rest.

## The checks

- **Cross-fit** (`full.py check`, `check.json`, and `test_the_sealed_questions_are_never_practised`): every scored
  question is one of the 399 sealed test questions. The practice runs every learned arm learned from are the 101
  dev questions (`ampup-<goal>-1/runs/fold1.jsonl`). No id is in both, and no practised question's text is a scored
  question's. So nothing served to a question was learned from its own run.
- **The mini's files**: every folder holds one file per sealed question, and its 120 mini files are byte-identical to
  what the mini's arm served (`check.json`, `test_each_notes_arm_is_the_minis_arm_at_full_size`).
- **Leaks**: no non-number match of a question's expected answer is left in any folder (`check.json`).
- **What the mini showed** (`full.py contexts <arm>`, `contexts-<arm>.json`): the adapter's whole context for each mini
  question (memory and advice), made from the full builds, against the mini session's trace, byte for byte. **All 120
  are identical for all five arms** (`openviking` and `openviking-learned` against `2026-10-20-mini-lme-2` and
  `2026-10-21-mini-lme-ovruns-advice`; the three AmpUp arms against `2026-10-22-mini-lme-skills-curve`). So on the
  mini's questions each full arm shows exactly what its mini arm showed, and the full numbers differ from the mini's
  only by the 279 other questions and run-to-run noise.
