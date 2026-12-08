# τ²-bench banking (banking_knowledge)

The code that ran and graded AmpUp Memory's τ²-bench banking numbers. Each file sits at the path the published run used. Lay it over `harness/common` to get a tree you can run:

```bash
harness/assemble.sh ~/ampup-bench tau2-banking
cd ~/ampup-bench
python3 -m evals run tau2-banking --arms files,ampup-nogoal-notes --model haiku55 --size full
```

`.manifest.tsv` lists every file, the private path it came from, and whether it was edited. `.common-requests.txt` lists what this folder needs from `harness/common`.

## Published numbers this reproduces

One session (`2026-10-22-full-tau2-arms`): 97 tasks × 3 runs = 291 conversations per arm.

- **Agent:** Claude Haiku 5.5 through OpenRouter.
- **Simulated customer:** `openai/gpt-5.2` on OpenRouter, at temperature 0.
- **Grading:** τ²'s database and action checks, with the action-args fix (`suites/tau-banking-10/regrade_actions.py`). Task_102's natural-language assertion is judged after the run by `codex exec` (gpt-6.1-sol).

| Arm (`evals/arms/tau2-banking/`) | Pass | vs `files` (95% CI) | $/conversation |
|---|---|---|---|
| `files` (all 698 documents as files, read-only shell) | 27.8% | | $0.0544 |
| `openviking` (OpenViking 0.4.23 search) | 20.3% | −7.6 [−13.4, −1.7] | $0.0526 |
| `openviking-learned` (OpenViking + its own learned experiences) | 21.6% | −6.2 [−12.4, 0.0] | $0.0698 |
| `ampup-goal-cold` (search + compiled procedure only, goal) | 21.0% | −6.9 [−12.7, −1.4] | $0.0606 |
| `ampup-nogoal-cold` (same, neutral goal) | 20.6% | −7.2 [−13.1, −1.7] | $0.0624 |
| `ampup-goal-notes` (search + learned note, banking goal) | 28.2% | +0.3 [−5.2, +5.8] | $0.0702 |
| `ampup-nogoal-notes` (search + learned note, neutral goal) | **30.9%** | **+3.1 [−3.4, +10.0]** | $0.0689 |

- Learned notes vs procedure only: +10.3 [+4.1, +16.8] with no goal, and +7.2 [+2.1, +12.7] with the goal.
- CIs are paired bootstraps by task: 10,000 resamples, seed 0. These are the ledger's recomputed intervals. The published ones differ only by resampling: OpenViking was published as [−13.7, −2.1], and notes vs procedures (no goal) as [+4.1, +17.2].
- The session analysis is `evals/advice/tau2-banking/ampup-full-1/analyze.py`.

Reference rows from other sessions:
- Sonnet 5.5: `files` 46.0%, and `memstore` (search only, no advice) 40.9%.
- Opus 5.5: `files` 50.5%.

Sonnet and Opus costs are list price × tokens: $0.46, $0.55 and $0.92 per conversation. The paper describes Sonnet's "+ AmpUp Memory" row as advice-learned. The run is `memstore` search only.

## Upstream data and harness (not included)

- **tau2-bench:** [github.com/sierra-research/tau2-bench](https://github.com/sierra-research/tau2-bench), MIT license.
  - Every run used commit `5bfa7e37b36656b37dc6d022156be6563c1007f3`.
  - The tasks and the 698 Rho-Bank documents are its `data/tau2/domains/banking_knowledge/`.
  - They are not copied here. Link or copy them to `data/tau2-banking-knowledge/{tasks,documents}`.
- **The tau2-bench checkout** goes at `taubench/` in the assembled tree. Set it up with `uv sync --frozen --extra knowledge` (`evals/remote/setup-tau2.sh` does this on a VM).

```bash
git clone https://github.com/sierra-research/tau2-bench taubench
git -C taubench checkout 5bfa7e37b36656b37dc6d022156be6563c1007f3
mkdir -p data/tau2-banking-knowledge
cp -r taubench/data/tau2/domains/banking_knowledge/tasks taubench/data/tau2/domains/banking_knowledge/documents data/tau2-banking-knowledge/
```

### Patches applied to tau2-bench @ 5bfa7e37

The benchmark spec lists four patches: `openrouter-only`, `mem0-oss`, `action-args-json` and `openrouter-cost`. Every run's manifest records all four as applied. The adapter checks each one with `git apply --check -R`.

The checkout was also "dirty" beyond those four. Its diff sha256 was `3bd5d097…`, which was not reproduced here. According to the private suites' own notes, the four sit on top of the OpenViking stack below.

**The order below was not re-verified here.** It is assembled from each patch's "apply on top of" note. Treat applying it cleanly at `5bfa7e37` as untested.

1. `suites/tau-banking-10/adapters/tau2-bench-zep.patch`: the retriever scaffold the OpenViking patch builds on.
2. `suites/tau-banking-10/adapters/tau2-bench-openviking.patch`: the OpenViking retriever and the `openviking` config.
3. `suites/tau-banking-97-openviking/adapters/tau2-bench-codex-api.patch`: `codex/<model>` agents. The playbook patch was written after it.
4. `suites/tau-banking-97-playbook/adapters/tau2-bench-openviking-playbook.patch`: the playbook configs, plus extra collections in the OpenViking retriever. The playbook prompt files it names are not shipped, and the published arms don't use them.
5. `suites/tau-banking-97-golden/adapters/tau2-bench-golden-openviking.patch`: the `golden_openviking` config. It is unused here, but the collections patch expects it.
6. `suites/tau-banking-97-openviking/adapters/tau2-bench-openviking-collections.patch`: fixes each config's collections in code, including `openviking_or`, which the OpenViking arms use.
7. `suites/tau-banking-10/adapters/tau2-bench-openrouter-only.patch`: every embedding and rerank call goes through OpenRouter.
8. `suites/tau-banking-10/adapters/tau2-bench-mem0-oss.patch`: the `mem0_or` config. It is unused by the published arms.
9. `suites/tau-banking-10/adapters/tau2-bench-action-args-json.patch`: compares JSON-string action arguments as values.
10. `suites/tau-banking-10/adapters/tau2-bench-openrouter-cost.patch`: records OpenRouter's charge per call.

The `files` and `memstore*` arms need only patches 7–10, if they apply without the OpenViking stack (also untested).

The memstore configs (`memstore`, `memstore_advice`) are not patched in. `suites/tau-banking-97-memstore/adapters/memstore_tau.py` registers them at run time, and `openviking_learned` is registered by `openviking_learned_tau.py`.

## Environment variables (by name)

| Variable | Needed for |
|---|---|
| `OPENROUTER_API_KEY` | Every run (agent, customer, OpenViking embeddings) |
| `AMPUP_BENCH_HOME` | Stores, caches and work folders. The default is `/var/tmp/ampup-bench`. A local store is served only at the path where it was built |
| `AMPUP_BENCH_CHECKOUTS`, `CLAUDE_TOKEN_DIR` | Read by common specs. `CLAUDE_TOKEN_DIR` matters only for `claude -p` shim models |
| `MEMSTORE_BIN` | The AmpUp Memory engine binary. If unset, `ampup-memory` (or `memstore`) on `PATH` is used |
| `EVALS_MEMSTORE_STORES`, `EVALS_DURABLE_URL` | Optional: where local stores live, and a durable copy of build archives |
| `MEMSTORE_URL`, `MEMSTORE_HEADERS`, `MEMSTORE_RANKING`, `MEMSTORE_ADVICE_DIR`, `MEMSTORE_ADVICE_SHA256S`, `OPENVIKING_ADVICE_DIR`, `OPENVIKING_ADVICE_SHA256S`, `MEM0_OSS_STORE` | Set by the adapter for each tau2 process. You don't set them |
| `OPENROUTER_KEY_FILE`, `ADVICE_PORT_BASE`, `ADVICE_ARGS` | The learn pipeline only (`evals/advice/...`) |

## Running each arm against a local AmpUp Memory store

1. **Build the search store** (`evals/builds/tau2-banking/memstore.yaml`):

   ```bash
   python3 -m evals build tau2-banking/memstore
   ```

   - The store is `store: local`, workspace `tau2_banking`, team `taubank`.
   - Its corpus is the 698 documents, one episode each (`suites/tau-banking-97-memstore/adapters/kb_to_episodes.py`).
   - Embeddings are local (`MEMSTORE_EMBED=local`, bge-small-en-v1.5). No model is called.

2. **Run.**

   ```bash
   python3 -m evals run tau2-banking --arms files,memstore,ampup-nogoal-notes,ampup-goal-notes --model haiku55 --size full
   ```

   - The adapter starts one `ampup-memory serve team:taubank <port> bench --local <store>` per store and scope, and points tau2's KB_search at it.
   - `memstore` is search only.
   - The `ampup-*` arms put a pinned advice file in the system prompt for each task, and check it by sha256. Those files are `evals/advice/tau2-banking/ampup-full-1/{goal,nogoal}/notes` and `ampup-cold-1/{goal,nogoal}/served`. They are learned artifacts and are not shipped.
   - `openviking` and `openviking-learned` restore the OpenViking workspace named in `evals/builds/tau2-banking/openviking*.yaml`.

3. **Learn the advice** (code only):

   1. Compile the goal over the documents (`evals/goals/banking-service.json`, or `neutral-tau2.json`).
   2. Run `evals/advice/ampup_fold.sh evals/advice/tau2-banking/ampup-{goal,nogoal}-1 <fold> <store>` for folds 1–3 (`evals/splits/tau2-banking/folds.json`). It records the Haiku practice runs of the other two folds, learns the notes, and routes the fold's tasks.
   3. Run `ampup-full-1/full.py notes` to cut each answer to its note, then `full.py crossfit` to check that no task is served anything learned from its own runs.
   4. The cold arms route on the pristine compiled store: `ampup-cold-1/{goal,nogoal}`, `exp.json` `cold: true`.

## Expected cost and time (from the ledger and the build specs)

| Item | Cost | Time |
|---|---|---|
| Scored run (Haiku arms), per conversation, agent + customer | $0.053–$0.070 (OpenRouter's charge) | not recorded for the full session. The mini (74 tasks, 3 arms) took about 18 min on 10 VMs |
| Full session (7 arms × 291) | about $125, from per-conversation costs | not recorded |
| OpenViking index (`openviking_or`) | $0.88, estimated from tokens at list price | not recorded |
| OpenViking-learned training | $21.13 | 11:50–15:28 plus 12 min (one day) |
| `memstore` search store | $0 (local embeddings) | not recorded |
| AmpUp goal compile and learning | not recorded in the ledger | not recorded |

## What can't be rerun publicly, and why

- **The pinned advice, built manifests, OpenViking archives and traces.** These are artifacts and are excluded, so a rerun learns them again and the result is a new build. The `memstore` build spec's replay check reads recorded traces (`suites/tau-banking-97-memstore/traces/...`) that are not shipped.
- **The goal-era engine.** The canonical notes and cold procedures were compiled, learned and routed with engine commit `d449757` (`goal set` / `goal compile`). The current public `ampup-memory` has no `goal` commands.
- **The NL-assertion judge and `codex/` models.** Both need the Codex CLI on a ChatGPT sign-in. The judge affects only task_102.
- **The Sonnet and Opus reference rows.** They ran through the `claude -p` shim, which needs a Claude Code subscription and `shim_reachable` from the orca-bench folder.
