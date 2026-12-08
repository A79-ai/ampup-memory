#!/usr/bin/env python3
"""OpenRouter Sonnet's reports on the ORCA mini, graded again by today's judge, as a reference beside the subscription run.

    python3 orca-bench/runs/sonnet-sub-1/rejudge_openrouter.py --work <scratch dir> \
        [--out results/orca-bench/2026-10-21-mini-orca-sonnet/openrouter-rejudge]

`orca-bench/runs/sonnet-arms-1` ran Sonnet 5.5 with no memory (arm `s-base`) through OpenRouter on the same 132 tasks,
with the same harness and instructions, and was graded by GPT-5.4. For each mini task this takes the trial that run
counted (a retry's over the main job's), copies its report, verdict, result, config and trajectory into --work (the
recorded trials are not touched), grades the copies with orca-bench/scripts/judge_codex.py (Codex gpt-6.1-sol, high
effort, as every session here is graded), and writes to --out:
- `rejudge/<trial>/reward.json`, `reward-details.json`, `endpoint.txt`: the new verdicts;
- `rows.jsonl`: one row per task in the results format (session `sonnet-arms-1, re-judged`), its trace the recorded
  trajectory, so evals.stats can pair it with this session's rows (compare.py --openrouter).
A trial already graded by the same judge is not graded again.
"""
import argparse
import glob
import json
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import results as R  # noqa: E402
from evals.adapters import openrouter_only  # noqa: E402
from evals.importers import orca as importer  # noqa: E402

RUN = os.path.join(ROOT, "orca-bench", "runs", "sonnet-arms-1")
JOBS = ["sonnet-pilot", "sonnet-pilot-retry", "sonnet-base-main", "sonnet-base-main-retry"]   # later ones win
JUDGE = os.path.join(ROOT, "orca-bench", "scripts", "judge_codex.py")
MINI = os.path.join(ROOT, "results", "orca-bench", "2026-10-21-mini-orca-passages-split", "none.jsonl")
SESSION = "sonnet-arms-1, re-judged"


def picks():
    """task -> the s-base trial sonnet-arms-1 counted for it."""
    mini = {json.loads(x)["task"] for x in open(MINI)}
    out = {}
    for job in JOBS:
        for d in sorted(glob.glob(os.path.join(RUN, job, "*"))):
            task, _, rest = os.path.basename(d).partition("-")
            if task in mini and rest.startswith("s-base__") and os.path.exists(os.path.join(d, "verifier", "reward.json")):
                out[task] = d
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--work", required=True)
    ap.add_argument("--out", default=os.path.join(ROOT, "results", "orca-bench", "2026-10-21-mini-orca-sonnet",
                                                  "openrouter-rejudge"))
    ap.add_argument("--model", default="gpt-6.1-sol")
    ap.add_argument("--tasks-dir", default=os.path.join(os.environ.get("AMPUP_BENCH_CHECKOUTS", os.path.expanduser("~/bench-checkouts")), "orca-bench/tasks/orca-bench"))
    ap.add_argument("--python", default=os.path.join(os.environ.get("AMPUP_BENCH_CHECKOUTS", os.path.expanduser("~/bench-checkouts")), "orca-bench/ORCA-bench/.venv/bin/python"))
    ap.add_argument("-j", type=int, default=16)
    a = ap.parse_args()
    got = picks()
    copies = {}
    for task, d in got.items():
        c = os.path.join(a.work, os.path.basename(d))
        for rel in ("verifier/report.md", "verifier/reward.json", "result.json", "config.json", "agent/trajectory.json"):
            src, dst = os.path.join(d, rel), os.path.join(c, rel)
            if os.path.exists(src) and not os.path.exists(dst):
                os.makedirs(os.path.dirname(dst), exist_ok=True)
                shutil.copy(src, dst)
        copies[task] = c
    r = subprocess.run([a.python, JUDGE, *sorted(copies.values()), "--tasks-dir", a.tasks_dir, "--model", a.model,
                        "--python", a.python, "-j", str(a.j)], capture_output=True, text=True,
                       env=openrouter_only(os.environ))
    print("\n".join((r.stdout or r.stderr).strip().splitlines()[-3:]))
    meta = importer._load(importer.META) or {}
    rows = []
    for task, c in sorted(copies.items()):
        keep = os.path.join(a.out, "rejudge", os.path.basename(c))
        os.makedirs(keep, exist_ok=True)
        for f in ("reward.json", "reward-details.json", "endpoint.txt"):
            if os.path.exists(os.path.join(c, "rejudge", f)):
                shutil.copy(os.path.join(c, "rejudge", f), os.path.join(keep, f))
        t = importer._trial(c)
        row = importer._row(t, "evals", meta, set(), 0)
        row.update(session=SESSION, arm="sonnet-openrouter", run=0,
                   trace=R.rel(os.path.join(got[task], "agent", "trajectory.json")))
        if row.get("grader"):
            row["grader"]["ref"] = R.rel(os.path.join(keep, "reward-details.json"))
        rows.append(row)
    with open(os.path.join(a.out, "rows.jsonl"), "w") as f:
        for row in rows:
            f.write(json.dumps(row, ensure_ascii=False) + "\n")
    scored = [x for x in rows if x["metrics"].get("accuracy") is not None]
    print(f"{len(rows)} rows, {len(scored)} graded; accuracy "
          f"{100 * sum(x['metrics']['accuracy'] for x in scored) / max(1, len(scored)):.1f}%")


if __name__ == "__main__":
    main()
