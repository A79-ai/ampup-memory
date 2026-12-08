<div align="center">

# AmpUp Memory Benchmarks

### Memory that makes agents better at the work they repeat

[AmpUp Memory](../README.md) · [Docs](https://docs.ampup.ai/ampup-memory/overview) ·
[Website](https://www.ampup.ai/ampup-memory) · [Quickstart](https://docs.ampup.ai/ampup-memory/quickstart)

</div>

***

## What is AmpUp Memory

AmpUp Memory is an open-source memory server for AI agents, written in Rust. It learns from the runs that went well
and serves what it learned before the next one.

Each task asks for advice (`get_advice`) and gets one skill for that kind of task: a note learned from earlier graded
runs or, before any exist, a procedure compiled from your documents. Underneath is a cited memory: documents and
conversations become passages and facts, and each fact quotes its source. Everything is stored as Apache Iceberg
tables in a catalog and bucket you run.

This page is how AmpUp ran every benchmark it publishes, and the results it claims. Every score, difference,
interval and cost on it comes from one file, [numbers.json](numbers.json), built from the per-task scores in
[results/](results/).

## Why AmpUp Memory

- **It learns from graded runs, not just from text.** Notes come from practice runs and their grades, so memory
  keeps what worked. On ORCA-bench, in one session, the same small model found 6.3% of incident root causes with no
  memory, 10.3% with a procedure compiled from the docs, and 35.2% with notes learned from 454 practice runs.
- **Better can also be cheaper.** On CRMArena-Pro, Claude Haiku 5.5 with learned notes answered 76.7% of questions
  against 57.6% without, at 49.6% lower agent cost per question. On ORCA-bench the notes arm cost 26.3% less per
  task than no memory.
- **A few facts can stand in for the whole history.** On LongMemEval-S, about 2,600 tokens of facts extracted under
  one goal answered 78.7% of questions; the whole history of about 103k tokens answered 77.7%. The difference is
  within noise, and the facts cost about 1/20 of the whole history's answering cost.
- **It is not a better recall engine.** On LoCoMo and LongMemEval, which test finding a fact again, AmpUp Memory scores
  below the full conversation and below Mem0. [Memory recall](#memory-recall-locomo-and-longmemeval) says why that is
  not what it is for.
- **The memory is in your own catalog and bucket.** It is written in Rust, runs as a single server binary, and
  stores everything as Apache Iceberg tables you run.

## Results

<!-- generated:begin chart -->
<p align="center">
  <img alt="Accuracy without and with AmpUp Memory on seven public benchmarks. DolphinBench 45.9% to 80.9% (+35.0; its search fixes were found on these test requests, and held out the gain is +25.4). ORCA-bench 6.3% to 35.2% (+28.9). CRMArena-Pro 57.6% to 76.7% (+19.1). ALFWorld 79.1% to 97.8% (+18.7). SWE-ContextBench 27.6% to 30.6% (+3.0). τ²-bench banking 27.8% to 30.9% (+3.1, within noise). LongMemEval-S 77.7% to 78.7% (+1.0, within noise, at about 1/20 of the whole history&#x27;s answering cost)." src="results.svg" width="860">
</p>
<!-- generated:end chart -->

Every benchmark, with its baseline and the 95% interval of the difference:

<!-- generated:begin results-table -->
| Benchmark | Measures | Baseline | With AmpUp Memory | Difference [95% CI] | Won / lost |
|---|---|---|---|---|---|
| [DolphinBench](#dolphinbench) † | Assistant requests done right, 460 tests both arms scored | 45.9% (Haiku reading the files) | **80.9%** | **+35.0 [+29.8, +40.2]** | 184 / 23 |
| [ORCA-bench](#orca-bench) | Incident root causes found, 253 tasks | 6.3% (no memory) | **35.2%** | **+28.9 [+20.4, +37.5]** | 75 / 2 |
| [CRMArena-Pro](#crmarena-pro) | CRM questions answered with SQL, 330 | 57.6% (SQL only) | **76.7%** | **+19.1 [+14.5, +23.9]** | 68 / 5 |
| [ALFWorld](#alfworld) | Household games solved, 134 unseen | 79.1% (no memory) | **97.8%** | **+18.7 [+9.5, +28.5]** | 26 / 1 |
| [SWE-ContextBench](#swe-contextbench) | Software issues resolved, 217 | 27.6% (no memory) | **30.6%** | **+3.0 [+0.2, +5.8]** | 18 / 7 |
| [τ²-bench banking](#tau2-bench-banking) | Bank support conversations passed, 291 | 27.8% (every policy as files) | **30.9%** | +3.1 [−3.4, +10.0] \* | 37 / 28 |
| [LongMemEval-S](#longmemeval-s) | Questions about a user's past chats, 399 | 77.7% (the whole history) | **78.7%** | +1.0 [−3.8, +5.8] \* | 48 / 44 |

\* Within noise: the 95% interval includes zero.<br>
† The search fixes behind this arm were found by reading failures on these 480 test requests; the held-out run in the same sessions is 46.5 → 71.9, +25.4 [+19.7, +31.1].
<!-- generated:end results-table -->

Not every result is a win. On τ²-bench banking the notes only tie reading every policy, and on SWE-ContextBench a
larger model alone still does better. On recall benchmarks AmpUp Memory does not beat the full conversation or Mem0.
All of it is reported below, as are Mem0 and OpenViking, the open-source agent memories run as arms, each marked by
whether it ran beside its baseline.

## How the runs work

- **Arms.** A run compares arms on the same tasks. The agent, prompt and tools stay the same; only what memory
  serves changes. The usual arms are:
  - no memory, or the benchmark's own way of reading the material (files, a shell, the whole history);
  - OpenViking, an open-source agent memory, and Mem0 Platform;
  - AmpUp Memory search with a procedure compiled from documents before any runs;
  - AmpUp Memory search with the note learned from earlier graded runs of that kind of task.
- **Practice and test never overlap.** Notes are learned only from practice runs that share nothing with a scored
  task. Each section says how its benchmark was split.
- **Notes.** Claude Opus 5.5 learned the notes from practice runs and their grades. `get_advice` matched each task
  to its note before the run, using Claude Haiku 5.5.
- **The evidence gate was off.** The runs served every learned note (`AMPUP_MEMORY_ADVICE_EVIDENCE=0`). The product
  default serves a note outside its trial arm only after it has helped 3 people, and that default is not what these
  runs measured.
- **Like for like.** A comparison is like for like only when both arms ran in the same session and through the same
  model connection: the OpenRouter API, or a Claude Code subscription through `claude -p`. Every other comparison is
  still shown, marked ‡, with the reason.
- **Statistics.** Differences are paired by task, over the tasks both arms scored. Intervals are 95% paired bootstrap
  intervals (seed 0, 10,000 resamples, percentile), over tasks, or over question groups where tasks share a
  question. Printed values are rounded once, half up, from the unrounded ones in [numbers.json](numbers.json).
- **Cost.** Cost is the mean measured agent cost per task at list price, over the same tasks as the score. It
  excludes judging, building the memory, learning the notes and routing a task to its note. Runs whose rows carry no
  cost say "not measured".
- **What is published.** [numbers.json](numbers.json) holds every figure on this page and where it came from.
  [results/](results/) holds the per-task scores of every arm (task ids and scores only), and
  [harness/](harness/) the code as it ran. Any interval can be recomputed with
  `python3 benchmarks/tools/paired_bootstrap.py BASELINE.csv ARM.csv` (add `--group-col group` where the section
  says tasks share a question). Full traces are a few GB; they are
  [available on request](https://www.ampup.ai/contact?subject=AmpUp%20Memory%20benchmark%20traces#contact-form).
- **How the page is kept honest.** The tables, the chart and its alt text are generated from numbers.json by
  `benchmarks/tools/render.py`, and CI runs `benchmarks/tools/check_numbers.py`, which fails if any percentage,
  difference, interval or cost written on this page or the README isn't in numbers.json.

## ORCA-bench

**Why it matters.** On-call work repeats: the same system fails in related ways. This tests whether notes learned
from past incidents help a small, cheap model find the next root cause.

**What it is.** [ORCA-bench](https://github.com/ORCA-bench/ORCA-bench) (Apache-2.0) simulates on-call
root-cause analysis on the OpenTelemetry demo shop, with faults injected through feature flags.

- **Task.** The agent gets a shell, the shop's source code, Grafana telemetry and a short complaint. It writes a
  report naming the root cause, or an empty report if nothing broke.
- **Data.** 293 tasks from six days of one shop: 132 Medium and 121 Hard incident tasks (50 questions about 13
  incidents) and 40 healthy controls.

**Results.** 253 incident tasks; each arm compared with no memory.

<!-- generated:begin orca-bench-arms -->
| Arm | Root causes found | vs no memory [95% CI] | Won / lost | Cost per task |
|---|---|---|---|---|
| No memory | 6.3% |  |  | $0.0329 |
| OpenViking search | 9.1% | +2.8 [−0.8, +7.2] | 11 / 4 | $0.0307 |
| OpenViking, with its own learning | 11.1% | +4.7 [0.0, +10.4] | 18 / 6 | $0.0325 |
| AmpUp Memory, procedure only (no runs yet) | 10.3% | +4.0 [+0.4, +8.4] | 14 / 4 | $0.0285 |
| AmpUp Memory notes | **35.2%** | **+28.9 [+20.4, +37.5]** | 75 / 2 | $0.0242 |
| AmpUp Memory notes, with a goal | 32.8% | +26.5 [+16.5, +36.8] | 70 / 3 | $0.0255 |
| OpenViking given the practice runs | 7.9% | +1.6 [−2.4, +6.3] ‡ | 11 / 7 | $0.0256 |
| Mem0 Platform given the practice runs | 8.3% | +2.0 [−1.2, +5.5] ‡ | 13 / 8 | not measured |

‡ Not run beside its baseline, so not a like-for-like comparison. OpenViking given the practice runs: different sessions (2026-10-22-full-orca-arms vs 2026-11-04-orca-openviking-runs-f1, 2026-11-04-orca-openviking-runs-f2). Mem0 Platform given the practice runs: ran 15 days later (Nov 6 vs Oct 22), through claude -p at medium effort instead of OpenRouter, and 134 of 293 tasks hit the 1-hour timeout.
<!-- generated:end orca-bench-arms -->

- **Invented root causes.** 28.5% of reports with no memory, 7.1% with notes.
- **Medium tasks.** 11.4% with no memory, 53.0% with notes.
- **Hard tasks.** 0.8% with no memory, 15.7% with notes and 17.4% with notes and a goal.
- **False alarms on the 40 healthy controls.** 22.5% with no memory, 17.5% with notes.
- **Cost.** The notes arm cost 26.3% less per task than no memory.
- **Mem0.** 117 of the 253 scored Mem0 tasks hit the 1-hour agent timeout and were graded as they stood.
- **More practice, better notes.** Every point below is on the same 253 tasks.

<!-- generated:begin orca-bench-curve -->
| Practice behind the notes | Root causes found |
|---|---|
| No memory | 6.3% |
| Procedure only, no runs | 10.3% |
| Notes after 135 runs | 16.2% |
| Notes after 284 runs | 19.8% |
| Notes after 454 runs | 35.2% |
<!-- generated:end orca-bench-curve -->

  The 135-run and 284-run points ran in a separate session. The 454-run point is the notes arm above, learned in one
  batch, not a third checkpoint of the same curve.
- **Against a larger model.** On the 132 Medium tasks, with the same grader and both costs measured on OpenRouter:

<!-- generated:begin orca-bench-larger -->
| Comparison | Baseline | With the arm | Difference [95% CI] | Won / lost | Cost per task |
|---|---|---|---|---|---|
| Haiku with notes vs Haiku alone | 12.9% | 55.3% | +42.4 [+28.2, +56.3] | 60 / 4 | $0.0288 → $0.021 |
| Haiku with notes vs Sonnet 5.5 alone | 40.2% | 55.3% | +15.2 [−3.1, +32.6] ‡ | 42 / 22 | $0.517 → $0.021 |

‡ Not run beside its baseline, so not a like-for-like comparison. Haiku with notes vs Sonnet 5.5 alone: different sessions (orca-bench/runs/sonnet-arms-1 (2026-10-16), re-judged 2026-10-21 vs 2026-10-21-mini-orca-passages-split).
<!-- generated:end orca-bench-larger -->

**Caveats.**

- **Practice grades named the answers.** A practice run's grade listed the expected root causes.
- **One shop.** All six days are one shop, so this measures learning from a system's own past incidents, not
  transfer to a new system.
- **Which tasks.** The 253 scored tasks are the Medium and Hard tasks an earlier no-memory run finished, not a
  random sample of the benchmark's 419.
- **Practice includes each task's own no-memory run.** The 454 practice runs are recorded no-memory runs, one of them
  on each scored task. A task reads only notes learned from the other group of days (below).
- **Grader.** GPT-6.1 Sol through the Codex CLI, not the leaderboard's GPT-5.4. One run per task and arm.

<details>
<summary><strong>How it was run</strong></summary>

**Setup.**

- **Agent.** Claude Haiku 5.5 through the OpenRouter API at temperature 1, in the terminus-2 agent, with a 150-step
  cap. One run per task and arm.
- **Practice.** 454 graded runs of the same agent with no memory.
- **Split.** The six days are dealt into two groups of three. A test task reads only notes learned from the other
  group's runs (216 or 238 of them), so practice and test never share an incident.
- **Arms.**
  - no memory;
  - OpenViking 0.4.23 search over the 464-file corpus, with and without what its own trainer learned from the same
    practice runs;
  - AmpUp Memory passage search plus a procedure compiled from documents before any runs;
  - AmpUp Memory search plus the learned note, with and without a goal;
  - OpenViking and Mem0 Platform given the same practice runs, in later sessions. Mem0 ran with Claude Haiku 5.5 at
    medium effort through `claude -p`.

**Scoring.**

- **Grader.** The benchmark's own rubric judge, on GPT-6.1 Sol at high effort.
- **Solved.** A task is solved when the report names every injected root cause.
- **Invented.** A report that names none of them, but isn't empty, counts as invented.
- **Scope.** Accuracy is over the 253 incident tasks; the controls count false alarms.
- **Intervals.** Resampled by question (50 questions on the 253 tasks, 25 on the 132 Medium).

</details>

<!-- generated:begin orca-bench-reproduce -->
**Reproduce.** The harness, with what can't be rerun as published: [harness/orca-bench/](harness/orca-bench/). Per-task scores for every arm: [results/orca-bench/](results/orca-bench/). The headline interval, +28.9 [+20.4, +37.5]:

```bash
python3 benchmarks/tools/paired_bootstrap.py benchmarks/results/orca-bench/haiku-none.csv benchmarks/results/orca-bench/haiku-ampup-notes.csv --group-col group
```
<!-- generated:end orca-bench-reproduce -->

## DolphinBench

**Why it matters.** Mem0's public test of an assistant that acts for one person across years of email, Slack,
calendar and CRM history.

**What it is.** [DolphinBench](https://github.com/mem0ai/dolphinbench) is Mem0's public agent-memory benchmark
(Apache-2.0).

- **Task.** An assistant acts for one person through simulated email, Slack, calendar and CRM tools, carrying out
  dated requests.
- **Data.** Three people, each with about 500,000 tokens of history over five years, and 200 requests per person.

**Read this first.** The search fixes behind the headline arm were found by reading failures on these 480 test
requests, so its +35.0 is not a held-out result. The held-out run in the same sessions is 46.5% → 71.9%,
+25.4 [+19.7, +31.1].

**Results.** 480 test requests. Each arm is compared with Claude Haiku 5.5 reading the history as files in the same
session, over the requests both scored.

<!-- generated:begin dolphinbench-arms -->
| Comparison | Reading the files, same session | With the arm | Difference [95% CI] | Won / lost | Cost per task, files → arm |
|---|---|---|---|---|---|
| AmpUp Memory notes, search fixed on these test requests † | 45.9% | **80.9%** | **+35.0 [+29.8, +40.2]** | 184 / 23 | $0.00756 → $0.00747 |
| AmpUp Memory notes, held out (round 4) | 46.5% | 71.9% | +25.4 [+19.7, +31.1] | 161 / 45 | $0.00722 → $0.0096 |
| AmpUp Memory search | 47.0% | 57.8% | +10.7 [+5.0, +16.6] | 116 / 67 | $0.00733 → $0.0073 |
| AmpUp Memory search + compiled procedures | 47.0% | 63.5% | +16.4 [+10.9, +21.9] | 126 / 51 | $0.00733 → $0.00741 |
| Mem0 Platform given the history and graded runs | 43.0% | 65.4% | +22.4 [+17.1, +27.6] | 139 / 37 | $0.00685 → $0.00549 |
| OpenViking given the history and graded runs | 38.5% | 43.7% | +5.3 [−0.2, +10.8] | 96 / 72 | $0.00617 → $0.00703 |
| OpenViking search | 42.0% | 46.8% | +4.8 [−0.9, +10.5] | 100 / 78 | $0.00621 → $0.00727 |
| Sonnet 5.5 + AmpUp Memory notes | 76.5% | 87.6% | +11.1 [+7.2, +15.1] | 73 / 21 | $0.117 → $0.0886 |
<!-- generated:end dolphinbench-arms -->

- **Which requests count.** A difference is over the requests both arms scored. The headline arm passes 81.3% of
  all 480 requests; it is 80.9% on the 460 it shares with Haiku's files arm, and 81.2% on the 468 it shares with
  Sonnet's (below).
- **Each gain against its own baseline.** Mem0 and OpenViking ran in their own sessions, each beside its own files
  arm, and those baselines scored differently (38.5% to 47.0%). Compare each gain with its own baseline, not the
  memory arms' scores with each other.
- **The search fixes.** The headline arm uses the same notes as the held-out round-4 arm, with AmpUp Memory's search
  fixed between the two runs:
  - recency is measured from the request's date;
  - search no longer claims a name is missing when it isn't;
  - note routing is sturdier;
  - search returns source passages that no fact cites.

  None of the fixes changed the memory, the notes or the model.
- **Against larger models.** These pairs ran in different sessions:

<!-- generated:begin dolphinbench-larger -->
| Comparison | Baseline | With the arm | Difference [95% CI] | Won / lost | Cost per task |
|---|---|---|---|---|---|
| Haiku with notes vs Sonnet 5.5 reading the files | 81.4% | 81.2% | −0.2 [−4.5, +4.1] ‡ | 51 / 52 | $0.119 → $0.00747 |
| Sonnet 5.5 with notes vs Opus 5.5 reading the files | 90.8% | 87.9% | −2.9 [−6.4, +0.4] ‡ | 25 / 38 | $0.287 → $0.0886 |
| Learned notes vs the compiled procedures they started from | 62.9% | 72.3% | +9.4 [+5.2, +13.5] ‡ | 77 / 32 | $0.00741 → $0.0096 |

‡ Not run beside its baseline, so not a like-for-like comparison. Haiku with notes vs Sonnet 5.5 reading the files: different sessions (sonnet-test-480 vs main-test-480). Sonnet 5.5 with notes vs Opus 5.5 reading the files: different sessions (opus-test-480 vs sonnet-climb-test-480). Learned notes vs the compiled procedures they started from: 90 of the 480 round-4 tasks ran in climb-test-check-r4, the procedures arm in climb-test-check; the other 390 share climb-test-rest.
<!-- generated:end dolphinbench-larger -->

  Claude Sonnet 5.5 reading the files cost 15.9× what Haiku with notes cost per task.

**Caveats.**

- **Costs are list prices.** The runs used a Claude Code subscription, so costs are the agent's tokens priced at
  the Claude API list price. Nothing was billed. Routing a task to its note and judging are not included.
- **Refused shell commands.** The files arms lose 11 to 25 requests each, where the isolation check refused the
  shell; the memory arms score all 480. Differences are over the requests both arms scored.
- **Grader.** GPT-6 Sol judges the meaning-based checks, not DolphinBench's GPT-5.6 Sol.
- **Who compiled the procedures.** Claude Sonnet 5.5 compiled part of the procedures, answering calls made under the
  Claude Opus 5.5 model id.
- **Harness versions.** The headline run ran on a harness commit that is not published; the harness here is the
  main-line version of the same code. The Mem0 and OpenViking runs come from a branch of the harness that was never
  merged, included in the harness as an overlay.

<details>
<summary><strong>How it was run</strong></summary>

**Setup.**

- **Agent.** Claude Haiku 5.5 at high effort, through Claude Code (`claude -p`) on a Claude Code subscription.
- **Memory.** Claude Haiku 5.5 extracted the facts. The procedures were compiled under the Claude Opus 5.5 model id
  (see Caveats), and Claude Opus 5.5 wrote the notes.
- **Split.** Per person: 20 practice, 20 validation and 160 test requests, so 480 test requests in all. Requests
  that depend on the same source message stay on the same side.
- **Learning rounds.** Notes were learned in rounds. A round was kept only if it beat the best so far on the 60
  validation requests. Round 4 learned from 180 practice runs.
- **Arms.**
  - the history as monthly files, read with a shell;
  - AmpUp Memory search with source lookup and 8 prefetched facts;
  - search plus procedures compiled from the history;
  - search, procedures and the learned note (round 4), and the same notes with the fixed search;
  - Mem0 Platform and OpenViking given the history and the graded practice runs, and OpenViking search;
  - Claude Sonnet 5.5 and Claude Opus 5.5 reading the files, and Sonnet 5.5 with the notes.

**Scoring.**

- **Grader.** DolphinBench's own checks on the log of tool calls. GPT-6 Sol judges the meaning-based checks.
- **Passing.** A request passes only if every check passes.

</details>

<!-- generated:begin dolphinbench-reproduce -->
**Reproduce.** The harness, with what can't be rerun as published: [harness/dolphinbench/](harness/dolphinbench/). Per-task scores for every arm: [results/dolphinbench/](results/dolphinbench/). The headline interval, +35.0 [+29.8, +40.2]:

```bash
python3 benchmarks/tools/paired_bootstrap.py benchmarks/results/dolphinbench/haiku-files-main.csv benchmarks/results/dolphinbench/haiku-notes-current-search.csv
```
<!-- generated:end dolphinbench-reproduce -->

## CRMArena-Pro

**Why it matters.** Business questions over a real-shaped CRM, where the hard part is knowing the company's
conventions, not writing SQL.

**What it is.** [CRMArena-Pro](https://github.com/SalesforceAIResearch/CRMArena) from Salesforce AI Research.
Its data is CC BY-NC 4.0, so no task content is copied here.

- **Task.** A SQL agent answers business questions about a simulated B2B Salesforce company (27 record types,
  29,221 records) while following a written policy.

**Results.** 330 scored questions.

<!-- generated:begin crmarena-pro-arms -->
| Arm | Right | vs SQL only [95% CI] | Won / lost | Exact match | Steps per question | Cost per question |
|---|---|---|---|---|---|---|
| SQL only | 57.6% |  |  | 51.8% | 5.1 | $0.00661 |
| SQL + AmpUp Memory notes | **76.7%** | **+19.1 [+14.5, +23.9]** | 68 / 5 | 70.9% | 3.9 | $0.00333 |
| SQL + Mem0 Platform given the practice runs | 63.3% | +5.8 [+1.5, +10.0] ‡ | 36 / 17 |  |  | $0.00615 |
| SQL + OpenViking given the practice runs | 61.8% | +4.2 [+0.6, +7.9] ‡ | 27 / 13 |  |  | $0.00726 |
| SQL + OpenViking search | 57.3% | −0.3 [−4.2, +3.6] ‡ | 21 / 22 |  |  | $0.00564 |

‡ Not run beside its baseline, so not a like-for-like comparison. SQL + Mem0 Platform given the practice runs: different sessions (advice-haiku-held vs mem0-held-or). SQL + OpenViking given the practice runs: different sessions (advice-haiku-held vs openviking-held). SQL + OpenViking search: different sessions (advice-haiku-held vs openviking-held).
<!-- generated:end crmarena-pro-arms -->

- **Cost.** The notes arm cost 49.6% less per question than SQL only. Its cost is the answering agent's alone.
- **Against larger models.** Claude Sonnet 5.5 and Claude Opus 5.5 ran through `claude -p` in separate sessions,
  on later days than the Haiku arms. Their costs are the list prices Claude Code reports, not charges.

<!-- generated:begin crmarena-pro-larger -->
| Comparison | Baseline | With the arm | Difference [95% CI] | Won / lost | Cost per question |
|---|---|---|---|---|---|
| Haiku with notes vs Sonnet 5.5 alone | 67.6% | 76.7% | +9.1 [+4.5, +13.6] ‡ | 46 / 16 | $0.0459 → $0.00333 |
| Haiku with notes vs Opus 5.5 alone | 67.3% | 76.7% | +9.4 [+5.2, +13.6] ‡ | 42 / 11 | $0.067 → $0.00333 |
| Sonnet 5.5 with notes vs Sonnet 5.5 alone | 67.6% | 78.2% | +10.6 [+6.4, +14.8] ‡ | 45 / 10 | $0.0459 → $0.0399 |

‡ Not run beside its baseline, so not a like-for-like comparison. Haiku with notes vs Sonnet 5.5 alone: different sessions (sonnet-sub-held vs advice-haiku-held); different connection (Claude Code subscription (claude -p) vs OpenRouter API). Haiku with notes vs Opus 5.5 alone: different sessions (opus-sub-held vs advice-haiku-held); different connection (Claude Code subscription (claude -p) vs OpenRouter API). Sonnet 5.5 with notes vs Sonnet 5.5 alone: different sessions (sonnet-sub-held vs sonnet-sub-advice-held).
<!-- generated:end crmarena-pro-larger -->

**Caveats.**

- **Grader conventions.** Practice and scored questions share the same 22 kinds of question (different questions),
  so part of the gain is the notes learning the grader's conventions, not only how the data is kept.
- **Our split.** The dataset has no train and test split; the 660 practice and 330 scored questions are AmpUp's own
  cut of the public B2B rows.
- **By kind of question.** Resampling the 22 kinds of question instead of questions widens the headline interval to
  [+8.8, +31.2].

<details>
<summary><strong>How it was run</strong></summary>

**Setup.**

- **Questions.** 22 kinds of question. Within each kind, the first 30 are practice (660 in all) and the next 15
  are scored (330 in all).
- **What memory saw.** Each practice run, its grade, and the right answer when the run was wrong.
- **Agent.** Claude Haiku 5.5 through the OpenRouter API, with the schema and one read-only SQL tool, for up to 30
  turns. One run per question.
- **Notes.** Claude Opus 5.5 wrote them.
- **Arms.**
  - SQL only;
  - SQL plus one `get_advice` call first, which returns the learned note for that kind of question;
  - SQL plus Mem0 Platform or OpenViking given the same practice runs, and OpenViking search, in a later session,
    from a branch of the harness that was never merged.

**Scoring.**

- **Automatic.** There is no model judge.
- **Correct.** An answer is right when its token F1 against the right answer is at least 0.5.
- **Exact match.** Also reported.

</details>

<!-- generated:begin crmarena-pro-reproduce -->
**Reproduce.** The harness, with what can't be rerun as published: [harness/crmarena-pro/](harness/crmarena-pro/). Per-task scores for every arm: [results/crmarena-pro/](results/crmarena-pro/) and [results/mem0-arms/](results/mem0-arms/). The headline interval, +19.1 [+14.5, +23.9]:

```bash
python3 benchmarks/tools/paired_bootstrap.py benchmarks/results/crmarena-pro/haiku-sql.csv benchmarks/results/crmarena-pro/haiku-sql-memory.csv
```
<!-- generated:end crmarena-pro-reproduce -->

## ALFWorld

**Why it matters.** The same household chores come up again and again. This tests whether advice learned from a
few practice games makes a small model finish more of them, in fewer steps.

**What it is.** [ALFWorld](https://github.com/alfworld/alfworld) (MIT) is a text game of household tasks: find,
heat, cool, clean and place objects in a house the agent can only read about.

- **Task.** The agent plays one game, with up to 50 decisions and a 3,500-character slot that each arm fills.
- **Data.** The 134 games of the public `valid_unseen` split, played once per arm, and 60 training games.

**Results.** 134 games; each arm compared with no memory.

<!-- generated:begin alfworld-arms -->
| Arm | Solved | vs no memory [95% CI] | Won / lost | Decisions per game | Cost per game |
|---|---|---|---|---|---|
| No memory | 79.1% |  |  | 22.2 | $0.00622 |
| Search over the training runs (BM25) | 82.8% |  |  | 18.5 | $0.00803 |
| AmpUp Memory advice | **97.8%** | **+18.7 [+9.5, +28.5]** | 26 / 1 | 12.8 | $0.00293 |
| Mem0 Platform given the training runs | 89.6% | +10.4 [+4.5, +17.0] ‡ | 16 / 2 |  | $0.00633 |
| OpenViking given the training runs | 86.6% | +7.5 [+2.2, +13.3] ‡ | 13 / 3 |  | $0.0076 |

‡ Not run beside its baseline, so not a like-for-like comparison. Mem0 Platform given the training runs: different sessions (2026-10-31-frozen vs 2026-11-06-mem0-runs-openrouter). OpenViking given the training runs: different sessions (2026-10-31-frozen vs 2026-11-04-openviking-runs).
<!-- generated:end alfworld-arms -->

- **Against search over the same runs.** AmpUp Memory advice scored +14.9 [+6.6, +24.2] over searching the training
  runs with BM25.
- **Through `claude -p`.** The same games through a Claude Code subscription, where Haiku alone already solves far
  more:

<!-- generated:begin alfworld-claude-p -->
| Arm | Solved | vs no memory [95% CI] | Won / lost | Cost per game |
|---|---|---|---|---|
| No memory | 91.8% |  |  | $0.00964 |
| AmpUp Memory advice | **97.8%** | **+6.0 [+2.2, +10.4]** | 9 / 1 | $0.00548 |
| OpenViking, with its own learning | 82.8% | −9.0 [−17.5, −1.5] | 3 / 15 | $0.0106 |
| Mem0 Platform given the training runs | 97.0% | +5.2 [+1.4, +9.6] ‡ | 10 / 3 | $0.00767 |

‡ Not run beside its baseline, so not a like-for-like comparison. Mem0 Platform given the training runs: different sessions (2026-11-04-openviking-learned vs 2026-11-06-mem0-runs).
<!-- generated:end alfworld-claude-p -->

  There, Mem0 (97.0%) and AmpUp Memory (97.8%) are within noise of each other. Claude Sonnet 5.5 alone solved 99.3%
  of the games and Claude Opus 5.5 alone 100.0%.

**Caveats.**

- **A public split.** The 134 games are the public unseen-validation split, not a private test set; one attempt per
  game per arm.
- **What the advice covers.** The learned advice covers lamps, cooling and heating. The heating advice was learned
  only from failed runs.
- **Mem0 and OpenViking ran later.** Their OpenRouter runs ran days after the baseline and AmpUp, so they are marked
  ‡.

<details>
<summary><strong>How it was run</strong></summary>

**Setup.**

- **Agent.** Claude Haiku 5.5 through the OpenRouter API at medium reasoning effort, up to 4,096 output tokens a
  decision and 50 decisions a game.
- **Practice.** 120 attempts on 60 training games, graded by the game.
- **Arms.**
  - no memory;
  - BM25 search over the training runs;
  - AmpUp Memory advice learned from the training runs;
  - Mem0 Platform and OpenViking given the same training runs.

**Scoring.**

- **Solved.** The game's own reward: the task is done within 50 decisions.
- **Intervals.** Resampled by source task (47 groups).

</details>

<!-- generated:begin alfworld-reproduce -->
**Reproduce.** The harness, with what can't be rerun as published: [harness/alfworld/](harness/alfworld/). Per-task scores for every arm: [results/alfworld/](results/alfworld/). The headline interval, +18.7 [+9.5, +28.5]:

```bash
python3 benchmarks/tools/paired_bootstrap.py benchmarks/results/alfworld/frozen-baseline.csv benchmarks/results/alfworld/frozen-memstore.csv --group-col group
```
<!-- generated:end alfworld-reproduce -->

## SWE-ContextBench

**Why it matters.** Real GitHub issues, with earlier tasks on the same repositories as practice: does experience on
a codebase help fix the next issue?

**What it is.** [SWE-ContextBench](https://github.com/jiayuanz3/SWEContextBench) is built on real GitHub issues.
Its repository states no license, so nothing is copied here.

- **Task.** Write a patch for an issue, starting from the repository at its base commit, with no git history or
  web access, within 900 seconds.
- **Data.** 357 target issues across 40 repositories, plus a history of 1,006 earlier tasks.

**Results.** 217 scored issues, two runs each.

<!-- generated:begin swe-context-bench-arms -->
| Arm | Resolved | vs no memory [95% CI] | Won / lost | Cost per run |
|---|---|---|---|---|
| No memory | 27.6% |  |  | $0.0219 |
| OpenViking search | 29.7% | +2.1 [−1.2, +5.5] | 19 / 12 | $0.0227 |
| OpenViking, with its own learning | 29.3% | +1.6 [−1.2, +4.6] | 17 / 9 | $0.024 |
| AmpUp Memory notes, with a goal | 30.0% | +2.3 [−0.5, +5.1] | 18 / 10 | $0.0245 |
| AmpUp Memory notes | **30.6%** | **+3.0 [+0.2, +5.8]** | 18 / 7 | $0.025 |
<!-- generated:end swe-context-bench-arms -->

- **All 354 scored targets.** Counting the targets that share a pull request with a history task too, the gain is
  smaller and no memory arm's interval excludes zero:

<!-- generated:begin swe-context-bench-all -->
| Arm | Resolved | vs no memory [95% CI] | Won / lost | Cost per run |
|---|---|---|---|---|
| No memory | 34.2% |  |  | $0.0198 |
| OpenViking search | 35.3% | +1.1 [−1.1, +3.4] | 24 / 17 | $0.0201 |
| OpenViking, with its own learning | 36.3% | +2.1 [0.0, +4.2] | 27 / 11 | $0.0213 |
| AmpUp Memory notes, with a goal | 36.2% | +2.0 [−0.1, +4.1] | 25 / 14 | $0.0215 |
| AmpUp Memory notes | 36.2% | +2.0 [0.0, +4.0] | 24 / 12 | $0.0226 |
<!-- generated:end swe-context-bench-all -->

- **A larger model does better.** Claude Sonnet 5.5 alone, through `claude -p` in a separate session, against Haiku
  with notes:

<!-- generated:begin swe-context-bench-larger -->
| Comparison | Baseline | Sonnet 5.5 alone | Difference [95% CI] | Won / lost | Cost per run |
|---|---|---|---|---|---|
| Sonnet 5.5 alone vs Haiku with notes, 217 issues | 30.6% | 35.5% | +4.8 [+0.5, +9.2] ‡ | 29 / 13 | $0.025 → $0.178 |
| Sonnet 5.5 alone vs Haiku with notes, all 354 | 36.2% | 40.7% | +4.5 [+1.4, +7.6] ‡ | 37 / 15 | $0.0226 → $0.163 |

‡ Not run beside its baseline, so not a like-for-like comparison. Sonnet 5.5 alone vs Haiku with notes, 217 issues: different sessions (2026-10-22-full-swe-arms vs 2026-10-22-full-swe-sonnet-sub); different connection (OpenRouter API vs Claude Code subscription (claude -p)). Sonnet 5.5 alone vs Haiku with notes, all 354: different sessions (2026-10-22-full-swe-arms vs 2026-10-22-full-swe-sonnet-sub); different connection (OpenRouter API vs Claude Code subscription (claude -p)).
<!-- generated:end swe-context-bench-larger -->

**Caveats.**

- **A narrow gain.** The interval only just excludes zero, and it is not corrected for testing four memory arms
  against the same baseline.
- **Sonnet's cost.** It is the list price the `claude -p` shim reported per call, not a charge.

<details>
<summary><strong>How it was run</strong></summary>

**Setup.**

- **Agent.** Claude Haiku 5.5 at medium effort through the OpenRouter API, driven by the Codex CLI 0.161.0. Two runs
  per issue and arm; a task's score is the mean of its two runs.
- **Practice.** One Haiku run on each history task. 739 of the 1,006 resolved.
- **Notes.** Claude Opus 5.5 wrote them.
- **Which issues count.** 137 targets were fixed by the same pull request a history task is named after, so they
  were left out, by a rule committed before the full run. That leaves 220, of which 217 were scored.
- **Leak scan.** A scan removed any note holding a target's id or code from its fix.
- **Arms.**
  - no memory;
  - OpenViking search, with and without its own learning;
  - AmpUp Memory search plus the learned note, with and without a goal;
  - Claude Sonnet 5.5 alone, from a separate session.
- **No compiled procedures** were used on this benchmark.

**Scoring.**

- **Grader.** The benchmark's tests, from upstream SWE-ContextBench at commit `12ad6ab`.
- **Resolved.** The failing tests now pass and the passing tests still pass.
- **Infrastructure failures.** A run that failed for infrastructure is left out of every arm.

</details>

<!-- generated:begin swe-context-bench-reproduce -->
**Reproduce.** The harness, with what can't be rerun as published: [harness/swe-context-bench/](harness/swe-context-bench/). Per-task scores for every arm: [results/swe-context-bench/](results/swe-context-bench/). The headline interval, +3.0 [+0.2, +5.8]:

```bash
python3 benchmarks/tools/paired_bootstrap.py benchmarks/results/swe-context-bench/haiku-none.csv benchmarks/results/swe-context-bench/haiku-ampup-notes.csv
```
<!-- generated:end swe-context-bench-reproduce -->

## tau2-bench banking

**Why it matters.** A support agent bound by 698 policy documents. It tests whether learned notes beat simply
giving the agent every policy.

**What it is.** [τ²-bench](https://github.com/sierra-research/tau2-bench) from Sierra Research (MIT), in its
banking knowledge domain.

- **Task.** A support agent serves simulated bank customers. It must answer from 698 policy documents and act
  through the bank's tools.

**Results.** 97 tasks × 3 conversations; each arm compared with the files arm.

<!-- generated:begin tau2-banking-arms -->
| Arm | Passed | vs files [95% CI] | Won / lost | Cost per conversation |
|---|---|---|---|---|
| All documents as files | 27.8% |  |  | $0.0544 |
| OpenViking search | 20.3% | −7.6 [−13.4, −1.7] | 21 / 43 | $0.0526 |
| OpenViking, with its own learning | 21.6% | −6.2 [−12.4, 0.0] | 23 / 41 | $0.0698 |
| AmpUp Memory, procedure only | 20.6% | −7.2 [−13.1, −1.7] | 16 / 37 | $0.0624 |
| AmpUp Memory, procedure only, with a goal | 21.0% | −6.9 [−12.7, −1.4] | 21 / 41 | $0.0606 |
| AmpUp Memory notes, with a goal | 28.2% | +0.3 [−5.2, +5.8] | 30 / 29 | $0.0702 |
| AmpUp Memory notes | **30.9%** | +3.1 [−3.4, +10.0] | 37 / 28 | $0.0689 |
<!-- generated:end tau2-banking-arms -->

- **Notes against the procedures they started from.** The notes are a clear gain over the compiled procedure alone,
  which fell behind reading every document:

<!-- generated:begin tau2-banking-procedures -->
| Comparison | Procedure only | Notes | Difference [95% CI] | Won / lost |
|---|---|---|---|---|
| Notes vs the procedure they started from | 20.6% | 30.9% | +10.3 [+4.1, +16.8] | 44 / 14 |
| The same, with a goal | 21.0% | 28.2% | +7.2 [+2.1, +12.7] | 37 / 16 |
<!-- generated:end tau2-banking-procedures -->

**Caveats.**

- **A tie.** The notes tied reading every document; the gain is within noise.
- **Procedures alone fell behind.**
- **Costs include the customer.** τ²'s counter records the agent and the simulated customer (GPT-5.2) together, and
  they can't be split.
- **One task is judged after the run.** task_102 is partly graded by a written assertion that GPT-6.1 Sol judged
  after the run.

<details>
<summary><strong>How it was run</strong></summary>

**Setup.**

- **Tasks.** 97, each run 3 times per arm.
- **Agent.** Claude Haiku 5.5 through the OpenRouter API.
- **Customer.** GPT-5.2 at temperature 0 plays the customer.
- **Split.** Tasks are grouped by the documents they need: 52 groups in 3 folds. Each fold's notes learn only from
  the other folds' practice, 592 Haiku conversations on 74 tasks in all.
- **What practice grades showed.** They listed the expected actions that weren't done, with names, ids and amounts
  removed.
- **Leak scan.** A scan of 376 task-specific strings found none in memory.
- **Procedures and notes.** Claude Opus 5.5 compiled the procedures and wrote the notes.
- **Arms.**
  - all documents as files, read with a shell;
  - OpenViking 0.4.23 search, with and without its own learning;
  - AmpUp Memory search plus a procedure compiled before any practice, with and without a goal;
  - AmpUp Memory search plus the learned note, with and without a goal.

**Scoring.**

- **Grader.** τ²'s programmatic checks on the bank's final database and the expected actions, averaged over the 3
  conversations.
- **Intervals.** Resampled by task, with its 3 conversations together.

</details>

<!-- generated:begin tau2-banking-reproduce -->
**Reproduce.** The harness, with what can't be rerun as published: [harness/tau2-banking/](harness/tau2-banking/). Per-task scores for every arm: [results/tau2-banking/](results/tau2-banking/). The headline interval, +3.1 [−3.4, +10.0]:

```bash
python3 benchmarks/tools/paired_bootstrap.py benchmarks/results/tau2-banking/haiku-files.csv benchmarks/results/tau2-banking/haiku-ampup-nogoal-notes.csv --group-col group
```
<!-- generated:end tau2-banking-reproduce -->

## LongMemEval-S

**Why it matters.** The standard test of remembering a user across many chats. It checks whether a few thousand
tokens of facts can stand in for a history of about 100,000 tokens.

**What it is.** [LongMemEval](https://github.com/xiaowu0162/LongMemEval) (MIT), in its cleaned LongMemEval-S
set.

- **Task.** One model call with no tools. The model reads what memory gives it, plus a dated question about the
  user's past chats, and answers briefly.
- **Data.** Each question has its own history of about 48 sessions.

**Results.** 399 test questions; each arm compared with the whole history.

<!-- generated:begin longmemeval-s-arms -->
| Arm | Right | vs the whole history [95% CI] | Won / lost | Median tokens | Answering cost per question |
|---|---|---|---|---|---|
| The whole history | 77.7% |  |  | 103,582 | $0.0264 |
| Best passages | 59.9% |  |  | 4,074 | $0.00151 |
| Generic facts | 57.4% | −20.3 [−25.6, −15.0] | 24 / 105 | 2,843 | $0.0012 |
| Goal facts | **78.7%** | +1.0 [−3.8, +5.8] | 48 / 44 | 2,640 | $0.00116 |
<!-- generated:end longmemeval-s-arms -->

- **The same, for far less.** Goal facts tie the whole history (the interval includes zero, so this is not a tested
  equivalence) at about 1/20 of the whole history's answering cost.
- **The goal is what matters.** The same extraction with no goal does much worse:

<!-- generated:begin longmemeval-s-facts -->
| Comparison | Other arm | Goal facts | Difference [95% CI] | Won / lost |
|---|---|---|---|---|
| Goal facts vs generic facts | 57.4% | 78.7% | +21.3 [+15.8, +26.8] | 112 / 27 |
| Goal facts vs best passages | 59.9% | 78.7% | +18.8 [+13.5, +24.1] | 104 / 29 |
<!-- generated:end longmemeval-s-facts -->

**Caveats.**

- **Extraction isn't in the costs.** The costs cover answering only. Extracting the facts costs about $0.13 a
  question (an estimate), about 5 times answering from the whole history. Each history is asked one question, so on
  this benchmark extracting costs more than reading the whole history.
- **A stronger reader.** In a separate run with Claude Haiku 5.5 reading and another judge, the whole history scored
  93.0%, 32 to 35 points above every memory arm.
- **Harness version.** The run's exact harness commit is not published; its adapter, spec, arms and goal are in the
  harness for reference.

<details>
<summary><strong>How it was run</strong></summary>

**Setup.**

- **Questions.** 399 sealed test questions:
  - 106 on time-based reasoning;
  - 106 across sessions;
  - 62 on facts that changed;
  - 56 on what the user said;
  - 45 on what the assistant said;
  - 24 on preferences.
- **Model.** GPT-5.6 Luna at temperature 0, through the OpenRouter API, extracted the facts and answered in every arm.
- **Extraction instructions.** Written on 101 separate development questions.
- **No learning from runs.** This tests the facts memory keeps, not notes.
- **Arms.**
  - the whole history;
  - the 12 best sessions, as their best 1,500-character windows;
  - the top 40 facts from extraction with no goal, with up to 3 source excerpts;
  - the same, from extraction under one goal: "remember a user across about 50 sessions: what they said,
    preferred, did and changed, as of the question's date".

**Scoring.** LongMemEval's official judge prompt and model, GPT-4o (`gpt-4o-2024-08-06`).

</details>

<!-- generated:begin longmemeval-s-reproduce -->
**Reproduce.** The harness, with what can't be rerun as published: [harness/longmemeval-s/](harness/longmemeval-s/). Per-task scores for every arm: [results/longmemeval-s/](results/longmemeval-s/). The headline interval, +1.0 [−3.8, +5.8]:

```bash
python3 benchmarks/tools/paired_bootstrap.py benchmarks/results/longmemeval-s/whole-history.csv benchmarks/results/longmemeval-s/goal-facts.csv
```
<!-- generated:end longmemeval-s-reproduce -->

## Memory recall: LoCoMo and LongMemEval

**Why it matters.** These are the benchmarks memory systems are usually compared on: can the agent find a fact from
a long conversation again?

**What it is.** [LoCoMo](https://github.com/snap-research/locomo) (CC BY-NC 4.0) and a sample of
[LongMemEval-S](https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned) (MIT), both run on Mem0's own
[memory-benchmarks](https://github.com/mem0ai/memory-benchmarks) harness (Apache-2.0), with the same models for every
arm.

**Results.**

<!-- generated:begin recall-table -->
| Benchmark | Questions | Full context (no memory) | Mem0 (self-hosted) | AmpUp Memory |
|---|---|---|---|---|
| LoCoMo | 1,540 | 97.8% | 97.5% | 97.1% |
| LongMemEval-S, 120-question sample | 120 | 96.7% | 95.8% | 89.2% |
<!-- generated:end recall-table -->

AmpUp Memory does not beat the full conversation or Mem0 on these benchmarks. On LoCoMo it is close to both; on the
LongMemEval sample it is clearly behind.

**Why this is not what AmpUp Memory is for.** A recall benchmark asks whether a stated fact can be found again, and
the strongest answer is usually to keep the whole conversation in context. AmpUp Memory is built to learn from
outcomes: which approach to a kind of task went well, graded, and what to do differently next time. Recall benchmarks
have no outcomes to learn from, so they measure the cited memory underneath, not the learning. The benchmarks above
measure the learning.

**Caveats.**

- **Tuned on the same questions.** On LoCoMo, AmpUp Memory's per-turn storage, goal and embedder were developed on
  the same 1,540 questions, so its 97.1% is not a held-out result.
- **Three sessions.** On each benchmark the three arms ran in three sessions, with the same harness, models and
  questions, so no difference between them is like for like.
- **Self-judging.** Claude Opus 5.5 answers and judges every arm. The endpoint can fall back to Claude Sonnet 5.5 when
  Opus refuses a call; how often it did in the full-context LoCoMo run is unknown.
- **No costs.** No per-question cost was recorded.
- **A sample.** The LongMemEval sample is 120 questions (20 of each kind), not the full 500; one question is 0.8
  points. It is a different setup from the [LongMemEval-S](#longmemeval-s) result above.
- **The shipped code.** AmpUp Memory's 89.2% on the LongMemEval sample is the shipped code. Its run and the
  full-context run on that sample come from branches of the harness that were never merged.

<details>
<summary><strong>How it was run</strong></summary>

- **Harness.** Mem0's memory-benchmarks at commit `4b61c5d`, retrieving up to 200 memories per question.
- **Models.** Claude Opus 5.5 answers and judges, and Claude Haiku 5.5 extracts, through `claude -p` on a Claude
  Code subscription. Mem0 and AmpUp Memory embed with `text-embedding-3-small`.
- **Questions.** LoCoMo's 1,540 non-adversarial questions; LongMemEval-S sampled 20 per question type with seed 42.
- **Arms.** The full conversation in context with no memory; Mem0 self-hosted (open source); AmpUp Memory with one
  episode per turn (LoCoMo) or per exchange (LongMemEval).

</details>

**Reproduce.** The harness as it ran: [harness/locomo/](harness/locomo/), and
[harness/longmemeval-s/](harness/longmemeval-s/) for the LongMemEval sample. Per-task scores:
[results/locomo/](results/locomo/) and [results/memory-recall/](results/memory-recall/).
