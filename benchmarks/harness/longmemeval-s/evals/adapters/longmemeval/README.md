# LongMemEval-S

## Through the runner (EV3)

`python -m evals run longmemeval` runs the benchmark's four arms, one per column of the paper's Table 1, with
the same answerer, prompt and official judge prompt. Only the memory differs. Everything it reads is in this repo:

- **Dataset.** LongMemEval's public `longmemeval_s_cleaned.json` goes in `data/longmemeval/`. It isn't
  committed; `python3 -m evals.adapters.longmemeval fetch` downloads it and checks the sha256 the benchmark spec
  pins.
- **Split.** the split of lme.py, an earlier internal LongMemEval harness, made again from the dataset: 399 sealed test questions, 101 dev,
  and a 30-question pilot from dev. The ids are in `data/longmemeval/{test,dev,pilot}.txt`, and
  `... longmemeval split --check` makes them again.
- **Answerer and prompt.** lme.py's prompt, word for word, through OpenRouter. The model and its arguments are the
  `--model`'s in [`../../models.yaml`](../../models.yaml):
  - `gpt56-luna-openrouter`, lme.py's answerer: temperature 0, at most 600 tokens (test-1 ran it);
  - `haiku55-medium`, Claude Haiku 5.5 as every other benchmark runs it: sent as `anthropic/claude-haiku-5.5`,
    temperature 1, reasoning effort medium, at most 16,384 tokens. OpenRouter prices a Haiku prompt of 100k tokens
    or more at 5× (`$0.50`/M in), and every full history is about 168k Claude tokens, so the `none` arm costs
    about $0.085 a question with Haiku (one checked: 170,642 tokens in, $0.0858).
- **Judge.** LongMemEval's own `get_anscheck_prompt`, copied into [`judge.py`](judge.py) under its MIT licence,
  run after the run, on the laptop, through Codex ([The judge](#the-judge-after-the-run-through-codex)). In the
  run a row is pending and no judge model is called.

| Arm | Kind | What the answerer reads |
|---|---|---|
| `none` | none | Every session of the question's history, in date order |
| `passages` | retrieval | memstore's passage search over the question's sessions, no facts: the 12 best sessions, each as its best-matching 1,500-character window |
| `openviking` | goal_blind | Generic memory: OpenViking 0.4.23 over the question's own collection, the top passages of one `find`, whole, until 11,400 characters are spent (what `goal-blind` serves), in date order ([4](#4-openviking-generic-memory)) |
| `goal-blind` | goal_blind | memstore with no goal: the top 40 facts that memstore's goal-blind extraction wrote, in date order, then the best window of up to 3 sessions behind them |
| `goal` | goal_specific | memstore with the [`longmemeval`](../../goals/longmemeval.json) goal: the same, from the facts the goal's extraction wrote on its branch |
| `ampup-goal` | retrieval | memstore's passage search (the goal-blind store's sessions, 11,400 characters, as `openviking`), and ahead of it memstore's advice for the question under the task goal ([advice](../../advice/longmemeval/README.md)); `ampup-nogoal` is the same under the neutral goal |

The memory arms read one build, `python -m evals build longmemeval`, made from
[`../../memory.yaml`](../../memory.yaml):
- one workspace, with one team scope per question (`q_<question id>`), so retrieval only sees that question's
  sessions;
- the base schema [`conversation`](../../schemas/conversation.json);
- the goal's branch, extracted with `extract --branch`;
- then main, extracted with memstore's goal-blind prompt (`MEMSTORE_EXTRACT_GOAL_BLIND=1`).

The branch is made before main is extracted, so it holds only the goal's facts. Both passes use GPT-5.6 Luna
(`model: luna`), the model the recorded `lme-v2` facts below were extracted with.

The goal-blind prompt is memstore's own: nine kinds of fact a teammate would want remembered (decision, owner,
how_to_enable and the rest). It doesn't read the scope's schema. So the goal-blind arm measures memstore as it
runs with no goal, on chat history it wasn't written for.

```bash
python3 -m evals.adapters.longmemeval fetch
source <your catalog env>          # MEMSTORE_BIN, MEMSTORE_PLATFORM and the rest; OPENROUTER_API_KEY
python -m evals build longmemeval  # two extraction passes over ~20k sessions: costs money
python -m evals run longmemeval --arms none,passages,goal-blind,goal --model gpt56-luna-openrouter --tasks pilot
python -m evals run longmemeval --arms none,passages,goal-blind,goal --model haiku55-medium --size mini
python -m evals judge longmemeval --session <session>   # on the laptop, through Codex: the rows' verdicts
```

For a catalog build the adapter starts its own `memstore serve --workspaces`, or reads `MEMSTORE_URL`; the Haiku
table's arms read a local store instead ([Serving the memstore arms](#serving-the-memstore-arms-one-store-one-server-decided-2026-10-20)). Each
trace keeps the question, the gold answer, what the answerer was shown (for `none`, its size and digest), the
answer and, once judged, the verdict.

### On spot VMs

Mini and full runs go to spot VMs, as τ²'s and ORCA's do ([`../../MINI.md`](../../MINI.md#where-a-run-runs-spot-vms));
`--on local` runs here, and a custom run (`--tasks`) runs here unless it says `--on vm`.
- **The pool** is `lme` ([`../../vms.yaml`](../../vms.yaml)): n2-standard-4 spot VMs from τ²'s prebaked image as it
  is (Ubuntu 24.04, Python 3.12, PyYAML, uv, `openviking-server` 0.4.23), without tau2-bench. An answer is one
  OpenRouter call, and a memory arm's search before it is local, so small VMs do. [`setup-lme.sh`](../../remote/setup-lme.sh)
  only checks them.
- **The dataset** isn't in the repo, so the spec's `remote: {dataset: true}` ships it: checked here against its
  pinned sha256, gzipped (74 MB), uploaded to `${EVALS_GCS_BUCKET}/stores/<sha256>.gz` once per content (again
  after 4 days, as the bucket keeps objects 7), copied into the session's folder, then unpacked on each VM into its
  copy of the repo and checked against the same sha256. The adapter checks it once more before the first question.
- **The key:** the shard starts with no key in its environment. The answerer reads `OPENROUTER_API_KEY` from the pool's
  secret file (`taubench/.env`, that key alone), which goes to each VM over ssh, never through the bucket (`_key`).
- **Sizes:** the mini on 6 VMs (20 questions each), the full on 10, 16 questions at once on each
  ([`../../benchmarks/longmemeval.yaml`](../../benchmarks/longmemeval.yaml) `remote`).

```bash
python -m evals run longmemeval --arms none --model haiku55-medium --tasks mini --limit 3 --on vm --vms 2   # a smoke
python -m evals run longmemeval --arms none,<memory arms> --model haiku55-medium --size mini
```

`remote watch` judges the collected rows here through Codex, then prints the report.

## The judge: after the run, through Codex

The only key a run needs is OpenRouter's, and every judge runs after the run, on the laptop, through the Codex CLI
([`../../MINI.md`](../../MINI.md#the-one-key)). LongMemEval's judge does too ([`codex_judge.py`](codex_judge.py)):
- **The prompt** is LongMemEval's `get_anscheck_prompt`, unchanged, sent to `codex exec -m gpt-6.1-sol` at high
  reasoning effort on the ChatGPT sign-in, with no API key in its environment and no output schema.
- **The reply** is read as LongMemEval's evaluate_qa.py reads it: correct when "yes" is anywhere in it, lowercased.
- **When:** `python -m evals judge longmemeval --session S` judges the pending rows and rewrites them and their
  traces (`grader`: the judge, its reply, its usage, cost 0); `remote watch` runs it after collecting. `--redo`
  judges every answered row again. A call the sign-in rate-limits is tried again after 30, 90 and 240 seconds;
  at 24 at a time it refused 21 of 480, so the default is 16.
- **The spec:** `judge: {kind: official LongMemEval prompt, model: gpt-6.1-sol, via: codex, reasoning_effort: high,
  official_model: gpt-4o-2024-08-06}`. `--model` names another Codex model.
- **Deviation.** LongMemEval's official judge model is GPT-4o (gpt-4o-2024-08-06), which a ChatGPT sign-in can't
  serve. Rows record which model judged them; compare arms within one judge.

**Calibration on recorded answers.** `python -m evals judge longmemeval --session test-1 --calibrate --tasks mini`
judged test-1's recorded answers to the 120 mini questions, all four arms, again with GPT-6.1 Sol, beside GPT-4o's
verdicts, which stay the session's grade. The Codex verdicts are in
[`calibration/codex-gpt-6.1-sol-high.mini.jsonl`](../../../results/longmemeval/test-1/calibration/), with the
summary beside them. No answer was made again.

| Arm | Agree | Cohen's κ | GPT-4o | GPT-6.1 Sol | Shift | vs `none`: GPT-4o → Sol |
|---|---|---|---|---|---|---|
| `none` | 116/120 (96.7%) | 0.90 | 76.7% | 80.0% | +3.3 | |
| `passages` | 118/120 (98.3%) | 0.96 | 65.0% | 66.7% | +1.7 | −11.7 → −13.3 |
| `goal-blind` | 118/120 (98.3%) | 0.96 | 65.8% | 67.5% | +1.7 | −10.8 → −12.5 |
| `goal` | 114/120 (95.0%) | 0.85 | 77.5% | 80.8% | +3.3 | +0.8 → +0.8 |
| all | 466/480 (97.1%) | 0.93 | 71.2% | 73.8% | +2.6 | |

- **GPT-6.1 Sol is a little more lenient.** Of the 14 disagreements, 13 are GPT-4o's no and Sol's yes.
- **Most are preference questions:** 9 of the 14. Their rubric asks whether a response "recalls and utilizes the
  user's personal information"; Sol accepts generic tips that touch it (κ 0.78 on that type, 47.5% → 58.8%).
  Every other type agrees on 78 to 80 of 80, knowledge-update on all.
- **The comparisons hold.** Each arm's difference from `none` moves by at most 1.7 points, and goal minus
  goal-blind goes from +11.7 to +13.3, well inside the mini's MDE of about 14.5.
- **Codex's use:** 11.3M input tokens (9.1M cached; Codex's own instructions are most of each call) and 4.7k out,
  on the flat-rate sign-in, in about 7 minutes.

## Results: the 399 sealed test questions (session `test-1`)

All four arms ran in one session, interleaved question by question, with one run each. The answerer was
gpt-5.6-luna and the judge gpt-4o-2024-08-06, in the run, as it was then; its verdicts stay the session's grade, and
GPT-6.1 Sol's on the mini's 480 answers are beside them ([The judge](#the-judge-after-the-run-through-codex)). The
memory arms read build `99bf49a04931f046`
(its manifest is not published: it names the private storage the build lived in). Rows and traces are in
[`results/longmemeval/test-1/`](../../../results/longmemeval/test-1/).

The sessions' manifests pin this repo at `26cac1760`, where the adapter was before its commits were rebased
onto main for merging. That commit is kept on the private repo's branch `archive/ev3-longmemeval-as-run`; its adapter is `asrun_test1.py` here. The arms then
named their build `{kind: memory}`, now `{kind: goal}`; it is the same build and the same snapshots.

| Arm | Correct | Context tokens, median | Paired with `goal` (95% CI, sign test) |
|---|---|---|---|
| `none` | 77.7% | 103,582 | goal +1.0 [−3.8, +5.8], p = 0.75 |
| `passages` | 59.9% | 4,074 | goal +18.8 [+13.5, +24.1], p < 0.001 |
| `goal-blind` | 57.4% | 2,843 | goal +21.3 [+16.3, +26.8], p < 0.001 |
| `goal` | **78.7%** | 2,640 | |

| Type | n | none | passages | goal-blind | goal |
|---|---|---|---|---|---|
| knowledge-update | 62 | 87% | 69% | 71% | 87% |
| multi-session | 106 | 73% | 42% | 49% | 68% |
| single-session-assistant | 45 | 96% | 82% | 84% | 84% |
| single-session-preference | 24 | 33% | 46% | 42% | 58% |
| single-session-user | 56 | 96% | 82% | 75% | 89% |
| temporal-reasoning | 106 | 70% | 55% | 41% | 81% |

- **The goal arm matches the full history at 1/39 of the tokens.**
  - It beats the full history on temporal questions (81% vs 70%): the goal's facts carry absolute dates.
  - It also beats it on preference questions (58% vs 33%).
  - It loses on multi-session questions (68% vs 73%), which need many facts at once.
- **The goal is what makes memstore's facts useful here.**
  - The goal-blind arm is the same memory, served the same way, with facts from memstore's goal-blind
    prompt. That prompt asks for nine kinds of fact a teammate would want (decision, owner, how_to_enable…)
    and doesn't read the scope's schema.
  - It scores 21 points lower, worst on temporal (41%) and multi-session (49%) questions.
- **Passage search finds the right sessions, but 12 windows of 1,500 characters lose the answer.**
  - On the pilot, its top 12 held an evidence session for 29 of 30 questions.
  - An earlier internal harness's `raw` setup scored 77.4% with 12 whole exchanges (6.1k tokens). This arm shows
    about 4k tokens of windows around memstore's match.
- **Against the recorded runs:**
  - In an earlier internal harness, memstore-x with its `lme-v2` facts scored 79.7%, and its graph-x 83.2%.
  - Mem0 scored 82.2% there (those runs are not published).
  - Here memstore extracts its own facts, through the goal.
- **What the goal's extraction leaves out.** memstore writes short typed facts, values of at most 20 words,
  and drops some specifics the questions need. On the pilot's misses:
  - "30 videos completed" became "learning Python through Corey Schafer's series";
  - a shift rotation became "an agent is named Admon";
  - an assistant's dessert-shop recommendation wasn't kept at all.
- **Pilot** (`pilot-4`, 30 dev questions): none 73.3%, passages 66.7%, goal-blind 56.7%, goal 66.7%.

### The build

- **Workspace.** `longmemeval_99bf49a049`, made with the AmpUp Memory engine at `46a0e7c` (then private) on a GCP n2-standard-32 VM. Its
  catalog stack was Polaris and S3, as in the AmpUp Memory engine's own test harness, with local bge-small embeddings.
- **Goal branch** (`longmemeval`): 20,454 sessions read, 180,358 facts. It ran in two runs, because the
  first stopped when the OpenRouter account ran out of credit, and the second was `--resume`. The manifest's
  totals count only the second run.
- **Main** (goal-blind): 20,454 sessions read, 209,720 facts, 21 older facts superseded.
- **Failures.** No session was given up on either branch.
- **Time.** The load took 6.5 minutes and the indexes 76 minutes. The goal-blind pass took 77 minutes,
  and the goal pass about the same over its two runs.
- **Extraction cost.** About $0.0026 a session on gpt-5.6-luna, so about $107 for both passes. Answers
  and judging for the 399 cost $12.07.
- **Durability.** The memory lived in the VM's own catalog, which keeps nothing once the VM stops. The
  snapshots in the manifest can't be read again. Making the build again from the same spec gives the same
  build id, but extraction by a model gives different facts.

Two things the first builds ran into are now part of `python -m evals build`:
- Linux's default limit of 1,024 open files broke memstore's connections at 8 scopes at once; the build now
  raises its own limit.
- An out-of-credit reply (402) counts as one of an episode's three tries; the build now stops at the first
  one, and `--resume` carries on.

## Serving the memstore arms: one store, one server (decided 2026-10-20)

The Haiku table's memstore arms read a `serve --local` store, the kind of build the runner ships to spot VMs (as τ²'s
`memstore` arm's), made by `python -m evals build longmemeval/goal-blind`
([`../../builds/longmemeval/goal-blind.yaml`](../../builds/longmemeval/goal-blind.yaml)):
- **One store, one team scope per question.** `${AMPUP_BENCH_HOME}/lme/<build id>` holds the 120 mini questions'
  sessions, each question in its own scope `team:q_<id>` (mini runs only; the dev practice runs are `none` and read no
  memory). One archive and one sha256 to ship and pin, however many questions.
- **One server per VM, reading any scope a request names.** The adapter starts one
  `memstore serve org <port> local --local <store>` with `MEMSTORE_SERVE_ANY_SCOPE=1`, and each request names its
  question's scope: `/search?scope=team%3Aq_<id>` (`/query` for `passages`). memstore allows that only on a server
  that identifies no one and listens on 127.0.0.1, which a local server is; a scope the store doesn't hold is refused
  (403). One bge-small load and one port for all of a VM's questions.
- **Every scope is indexed in the build.** A server indexes only the scope it serves, so a scope read through
  `?scope=` is searched through the index the build made for it (without one it ranks the whole scope unindexed,
  60–120 s a query). The build serves each scope alone (`serve team:q_<id> --local`, three side by side) until a
  query's cursor shows it read the passage index (and the fact index, once there are facts), then archives the store.
  Side by side, the servers write their own index folders and, at start, memstore's own ledger (one server's entry
  can overwrite another's in `catalog.json`); the build checks that no scope's tables moved, then reads every scope
  through one any-scope server, as a run does, before archiving (`serve_any_scope: true`).
- **Checked** with memstore d449757 on a 3-question store (no extraction): the one any-scope server answered each
  question's passage search from that question's index in 0.02–0.18 s, with only its own sessions; a scope not in
  the store got a 403. Indexing took 47 s a scope alone and 20 s a scope three at a time (load average about 20).
- **Not chosen:**
  - a server per question: up to 20 servers a VM, each loading bge-small, or one started per question;
  - a store per question: 221 archives, and extraction and indexing per store.
  `serve --local` without MEMSTORE_SERVE_ANY_SCOPE serves its one scope and refuses a request that names another team
  (`x-memstore-team`), which is how the catalog builds were read.
- **Shipped as τ²'s is.** The `goal-blind` and `passages` arms name `build: {kind: workspace, spec:
  longmemeval/goal-blind}`, a `store: local` spec, which `remote.served_build` ships: the archive is unpacked at the
  same path on each VM, and the lock's Linux memstore goes to `/opt/evals/memstore`. The AmpUp arms read the same store
  beside their advice files (`served/<question id>.md`). `goal` and `ampup-goal` still name the old catalog build
  until they are moved.

### The goal-blind build

- **Engine.** memstore d449757, `evals/memstore.lock`, as every AmpUp build and server in the Haiku table
  (`~/ampup/checkpoints/APPLES.md`); the macOS build makes the store and the lock's Linux build serves it on the VMs.
  The any-scope server works there (checked on the built store below).
- **Extraction.** `memstore extract team:q_<id> --local <store>` in each scope, one scope at a time (one process owns a
  store), with `MEMSTORE_EXTRACT=openrouter`, `_MODEL=anthropic/claude-haiku-5.5`, `_GOAL_BLIND=1` and 16 calls in flight.
  A scope runs again (up to 3 runs) while its last run left an episode failed or it has read fewer episodes than it
  holds.
- **Cost, paid once.** Calls go through [`meter.py`](../../../orca-bench/runs/ampup-goal-1/tools/meter.py), a
  pass-through to openrouter.ai that logs each reply's charge; the manifest's `cost` is its total. The build stops once
  the meter passes `extract.max_usd` ($25), and `python -m evals build longmemeval/goal-blind --resume` carries on from
  the progress file beside the store. (d449757 has no model-call cache; a memstore with one, #223, would keep every
  reply in `${AMPUP_BENCH_HOME}/model-cache`.)
- **Built** 2026-10-20: build `f36299eac348087d`, `evals/builds/longmemeval/built/goal-blind-f36299eac348087d.json`.
  - 120 scopes, 5,764 sessions read, 24,323 facts, 0 failed (24 scopes needed a second run for a reply that didn't
    parse).
  - $5.56 metered (5,781 Haiku calls, 22.5M tokens in, 6.6M out), about $0.001 a session.
  - Indexing took about 50 minutes, three scopes at a time on a busy laptop.
  - Read through one any-scope server: 120 scopes, each from its own indexes, 0.05 s a query (slowest 1.9 s).
  - Archive: 191 MB, sha256 `103365ce58c32c6a…`, durable copy
    `${EVALS_DURABLE_URL}/longmemeval/memstore-local/f36299eac348087d-103365ce.tar.gz`.
  - A 2-question local smoke (`lme-smoke-ampup-local-1`) ran `none`, `ampup-nogoal` and `ampup-goal` through it.
- **Not used:** an earlier build of dev and the mini at f3bb93a, before APPLES.md fixed d449757, was stopped at 136 of
  221 scopes ($5.76).
- **The one key.** Extraction gets `OPENROUTER_API_KEY` as `MEMSTORE_EXTRACT_KEY` and no other key; the servers get none.
