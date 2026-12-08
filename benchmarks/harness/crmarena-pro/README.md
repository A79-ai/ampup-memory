# CRMArena-Pro (B2B)

This folder holds the code that ran and graded AmpUp Memory's published CRMArena-Pro results.

In this experiment, an agent answers CRM questions with read-only SQL over the B2B organization's SQLite database.
The memory arm also gets AmpUp Memory's `get_advice`. That advice is learned from the agent's own graded practice
runs on *other* questions.

A run is scored with token F1 ≥ 0.5 against the gold answer. CRMArena's exact match is also recorded.

The files keep the paths the published runs used. Lay them over `harness/common`, then run from the assembled tree.
The scripts run as `python3 -m evals.adapters.crmarena.*` and change into the tree root.

```bash
harness/assemble.sh ~/ampup-bench crmarena-pro                                # main-line arms
harness/assemble.sh ~/ampup-bench crmarena-pro crmarena-pro/branch-overlay   # + the Mem0 / OpenViking arms
```

The second command also leaves an inert `branch-overlay/` copy in the tree, which you can delete.

`.manifest.tsv` gives each file's source and lists every change made to it:

- `main:` files come from the harness's main line.
- `crmarena-branch:` files come from a branch that was never merged. That branch holds the Mem0 and OpenViking arms.

## Results this code produced

The 330 held-out questions are 15 for each of the 22 question types. The practice set is 660 other questions of the
same types (30 per type). The ids are in `results/crmarena-pro/advice-haiku-held/raw/sets.json`.

| Arm | Accuracy | $/question | Cost basis |
|---|---|---|---|
| Haiku 5.5, SQL | 57.6% (190/330) | 0.0066 | OpenRouter, billed |
| Haiku 5.5, SQL + AmpUp Memory advice | **76.7%** (253/330) | 0.0033 | OpenRouter, billed (answering only) |
| Sonnet 5.5, SQL | 67.6% (223/330) | 0.0459 | `claude -p` on a subscription, API-equivalent |
| Sonnet 5.5, SQL + its own advice | 78.2% (258/330) | 0.0400 | same; includes routing |
| Opus 5.5, SQL | 67.3% (222/330) | 0.0670 | same |
| *Branch:* Haiku 5.5, SQL + Mem0 Platform over the articles + the 660 graded runs | **63.3%** (209/330) | 0.0062 | OpenRouter, billed |
| *Branch:* Haiku 5.5, SQL + OpenViking over the articles + the same runs | **61.8%** (204/330) | 0.0073 | OpenRouter, billed |
| *Branch:* Haiku 5.5, SQL + OpenViking search over the 194 knowledge articles | 57.3% (189/330) | 0.0056 | OpenRouter, billed |

These are paired differences on the same 330 questions, from a bootstrap with 10,000 resamples and seed 0:

| Comparison | Difference [95% CI] | Won / lost |
|---|---|---|
| Haiku + advice vs Haiku | +19.1 [+14.5, +23.9] | 68 / 5 |
| Sonnet + its advice vs Sonnet | +10.6 [+6.4, +14.9] | 45 / 10 |
| Haiku + advice vs Sonnet | +9.1 [+4.5, +13.6] | 46 / 16 |
| Haiku + advice vs Opus | +9.4 [+5.2, +13.6] | 42 / 11 |

The published interval for the headline is [+14.5, +23.6]. It comes from the run's own `compare.py` bootstrap, which
uses 4,000 draws and seed 7.

**Learning curve.** The s20 and s50 sessions cover the 13 types where the SQL agent missed at least 6 practice
questions. Each was re-split 20/80 and 50/50. For 77 of those questions, accuracy by practice runs per type was:

| Practice runs per type | 0 | 9 | 22 | 30 |
|---|---|---|---|---|
| Accuracy | 32.5% | 61.0% | 62.3% | 64.9% |

**Cost and time.**

- The practice runs cost $4.18 on OpenRouter (Haiku, 660 questions, 58.5% right). They are learning material and
  were never scored.
- The Haiku + advice cost covers answering only. It leaves out the routing call, the Opus learning and the practice
  runs.
- Sonnet and Opus costs are Claude Code's API-equivalent figures, and nothing was billed per call.
- Wall-clock time: not recorded.

**Caveats.**

- Practice and held-out questions share the same 22 types, and advice is learned per type. So "held out" means held-out
  questions, not held-out kinds of question.
- Part of the gain comes from learning the grader's F1 conventions.
- If you cluster by type instead of by question, the headline is +19.1 [+8.8, +31.2].
- The arms ran on different days and with different memstore builds:
  - The Haiku arms ran on Oct 24–25 and share a session.
  - Sonnet alone ran on Nov 2, Opus on Nov 3, and Sonnet + advice on Nov 4.

## Upstream dataset and license

- **Tasks:** [Salesforce/CRMArenaPro](https://huggingface.co/datasets/Salesforce/CRMArenaPro) on Hugging Face, config
  `CRMArenaPro`, split `b2b` (2,140 rows).
  - The file is `tasks_b2b.json`, pinned at revision `8c055f5b45f15f7d996ee99277c4d0ea5049c6a8`.
  - Each task's `idx` is the id used in every row and split file here.
- **Database:** [SalesforceAIResearch/CRMArena](https://github.com/SalesforceAIResearch/CRMArena), file
  `local_data/crmarenapro_b2b_data.db`, pinned at commit `521c1262162bb32f8f55b07193bb3931901e3587`. It has 27 tables
  and 194 knowledge articles.
- **License:** both are by Salesforce AI Research and released under **CC BY-NC 4.0**. Keep this attribution next to
  anything you publish from them.
  - **Non-commercial:** the license does not allow commercial use of the data.
  - **Not redistributed here:** this folder contains no task text, policies, queries, gold answers or CRM records. It
    contains only integer ids and question-type names, in `sets.json`, `s20.json` and `s50.json`.
- **What the published runs read:** an internal copy of the same eval directory. It held `tasks_b2b.json`,
  `crmarena_b2b.db` and a train/test `split.json`.
  - Every id this harness scored exists in the public b2b split with the same type and gold answer.
  - The public DB matches the internal one's shape: 27 tables and 194 articles. A byte-for-byte comparison was not
    possible.
  - `split.json` is not public. `sets.json` is what was cut from its train list, as the first 30 and next 15 ids of
    each type, and the scripts use it as is.

Fetch both files into the eval directory the scripts read:

```bash
python3 -m evals.adapters.crmarena.dataset fetch          # into $CRM_DS (default ~/data/crmarena); prints sha256s
```

## Environment (names only)

| Name | Used for |
|---|---|
| `CRM_DS`, `CRM_DB` | The eval directory (`tasks_b2b.json`) and the SQLite file (default `$CRM_DS/crmarenapro_b2b_data.db`). |
| `OPENROUTER_API_KEY` (or `OR_KEY_FILE`) | The agent (Haiku via OpenRouter), and AmpUp Memory's learning and routing in the Haiku sessions. |
| `CRM_API_URL` | Another OpenRouter-style endpoint for the agent. The Sonnet and Opus runs used `evals/claude_shim.py` on a Claude Code subscription, which signs in with `CLAUDE_CODE_OAUTH_TOKEN`. |
| `MEMSTORE_BIN` | The AmpUp Memory binary (default: `ampup-memory` on PATH). |
| `MEMSTORE_TOKEN` | The bearer token sent to `get_advice` (default `local`). |
| `CRM_WORK` | Where the local stores go (default `$CRM_DS/work`). |
| `MEM0_API_KEY` or `MEM0_KEY_FILE`, and `MEM0_USER_PREFIX` | The Mem0 arm (branch). |
| `AMPUP_BENCH_HOME` | Where the branch build specs expect the Mem0 and OpenViking work folders. |

## Running the arms

Every memory arm uses a local store, `ampup-memory serve --local <dir> org <port>`. No catalog is needed.

**Haiku, the published session.** `evals/adapters/crmarena/advice_run.sh held`:

1. Runs SQL on the 660 practice questions and the 330 held-out questions.
2. Records and rewards the practice runs in a fresh local store (`advice_record.py`).
3. Runs `ampup-memory advice org --local <store>` to learn advice per situation. The teacher is Opus 5.5.
4. Answers the 330 questions with SQL + `get_advice`.

`advice_run.sh s20` and `advice_run.sh s50` run the learning-curve splits. They reuse the held session's SQL answers.
Then `python3 -m evals import crmarena` writes the normalized rows.

**Sonnet and Opus.** Start the shim:

```bash
python3 -m evals.claude_shim --port 18750 --workers 4 --stop-at 0.8
```

- **SQL alone.** Run `advice_sql.py` with `CRM_API_URL=http://127.0.0.1:18750/api/v1/chat/completions` and
  `--model anthropic/claude-sonnet-5.5` (or `claude-opus-5.5`) on the held ids.
- **Sonnet + its own advice.** Use `results/crmarena-pro/sonnet-sub-advice-held/raw/run_learn.sh` and then
  `run_advice.sh`. The second shim command is in that script's header.
- **Analysis.** `compare.py` in the same folder holds the analysis. It reads the run's raw rows, which are not shipped.

**Branch arms.** These need the overlay.

- **`openviking`.**
  1. Build the index with `evals/builds/crmarena-pro/openviking_ingest.py --db $CRM_DB ...`. This needs
     openviking-server 0.4.23, embeddings through OpenRouter and a summary model.
  2. Serve the index: `python3 -m evals.adapters.crmarena.openviking_arms serve --archive <ws.tar.gz> --sha256 <sha>
     --dir <dir>`.
  3. Answer with `advice_sql.py ... --kb-url http://127.0.0.1:9545`.
- **`openviking-runs`.**
  1. Index the 660 graded practice runs with `common/evals/builds/openviking_runs_ingest.py`, using the openviking
     archive as base and `--collection-prefix crm-runs`.
  2. Answer with `--kb-url ... --kb-collections crm-knowledge,crm-runs`.
- **`mem0-runs`.**
  1. Make the store in your own Mem0 Platform account with `common/evals/builds/mem0_ingest.py`: run `docs`, then
     `episodes` (Opus 5.5 writes each run up), then `add` and `export`. Use the same sources, written to
     `${AMPUP_BENCH_HOME}/mem0-work/crmarena`.
  2. Answer with `advice_sql.py ... --mem0-docs <that folder>/docs.jsonl.gz --kb-collections crm-knowledge,crm-runs`.
     Before the run, it checks each user id's memory count.

## What can't be rerun as published, and why

- **The learned advice and stores.** The published stores were local working folders and are not public.
  - mem0's extraction and OpenViking's summaries are model output, so a rebuild gives other memories and other
    advice.
  - The served advice and raw rows are not shipped. They contain CC BY-NC task content: questions, policies and gold
    answers.
- **Claude Code subscription runs.**
  - Sonnet and Opus ran through `claude -p` on a subscription.
  - Some of OpenViking's and mem0's build-time summaries and episodes also ran that way.
  - You can rerun these on your own subscription, but they give no billed cost and no fixed model snapshot.
- **The Mem0 Platform store.** It lived in an account that is not public. Its docs and memories exports were never
  published, and the spec's memory counts were never filled in.
- **The OpenViking index archives.** They were never uploaded.
- **The branch.** The Mem0 and OpenViking arms come from a branch that was never merged.
  - `branch-overlay/evals/adapters/crmarena/advice_sql.py` is that branch's version. It is a superset of the main-line
    file and adds `--kb-url`, `--mem0-docs`, `--kb-collections`, `--advice-files` and `--effort`.
- **The internal split.** `split.json` is not public. `sets.json` replaces it for the published sets, but a new cut
  from a different train list can't be reproduced exactly.

## Not included

- The script that loaded runs into a hosted internal memory through an operator API.
- `evals/adapters/crmarena/generated/` and the other adapter scripts, which belong to earlier, unpublished
  experiments.
- Every raw `*.jsonl` file, trace, served note and log.
- The internal adapter README.
