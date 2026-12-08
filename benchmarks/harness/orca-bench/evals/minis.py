"""The mini splits (evals/MINI.md), made from data in this repo by rules that never read a memory arm's results.

    python -m evals minis            # write evals/splits/<benchmark>/mini.txt
    python -m evals minis --check    # each file matches its rule

- orca-bench: the 132 Medium incident tasks of the 293-task subset, by the benchmark's own tier label
  (orca-bench/task_meta.json). Hard tasks sit at Haiku's floor (0.8%), and the controls run in full runs.
- tau2-banking: the 74 tasks that agents given the exact required documents (every recorded `*golden*` arm)
  pass at least 10% of the time. The other 23 almost no agent passes even with the answer's documents in hand.
- longmemeval: 20 questions of each of the six question types from the 399 sealed ones (types as the test-1
  rows record them), the 20 whose sha256 of `mini|<id>` sorts first: fixed, and blind to outcomes.

SWE-ContextBench's mini run is its own Lite spec (swe-context-bench, 99 tasks), the Full spec's `lite` split;
its full run is swe-context-bench-full. Code review and alerts have no mini run.

`--check` also checks that the sizes agree with each other: every size's split and baseline arm exist, a mini's
tasks are among its full run's, and a mini kept in another spec is that spec's split of the full benchmark.
"""
import collections
import glob
import hashlib
import json
import os

from evals import results as R
from evals import specs

OUT = os.path.join(R.ROOT, "evals", "splits")
TAU2_ORACLE_FLOOR = 0.10
LME_PER_TYPE = 20


def _lines(path):
    with open(os.path.join(R.ROOT, path)) as f:
        return [line.strip() for line in f if line.strip()]


def orca():
    meta = json.load(open(os.path.join(R.ROOT, "orca-bench", "task_meta.json")))
    ids = _lines("orca-bench/runs/memory-arms-1/subset_ids.txt")
    return sorted(t for t in ids if meta[t]["tier"] == "medium" and not meta[t]["control"])


def tau2():
    passes = collections.defaultdict(list)
    for p in glob.glob(os.path.join(R.RESULTS, "tau2-banking", "*", "*golden*.jsonl")):
        for line in open(p):
            r = json.loads(line)
            if r["metrics"].get("pass") is not None:
                passes[r["task"]].append(r["metrics"]["pass"])
    tasks = specs.tasks(specs.benchmark("tau2-banking"))
    missing = [t for t in tasks if not passes[t]]
    if missing:
        raise SystemExit(f"tau2-banking: no oracle runs for {', '.join(missing)}")
    return sorted(t for t in tasks if sum(passes[t]) / len(passes[t]) >= TAU2_ORACLE_FLOOR)


def longmemeval():
    sealed = set(specs.tasks(specs.benchmark("longmemeval")))
    kinds = {}
    for r in R.load("longmemeval", "test-1"):
        if r["task"] in sealed:
            kinds[r["task"]] = r["attrs"]["type"]
    if set(kinds) != sealed:
        raise SystemExit("longmemeval: results/longmemeval/test-1 doesn't cover the 399 sealed questions")
    by = collections.defaultdict(list)
    for t, k in kinds.items():
        by[k].append(t)
    key = lambda t: hashlib.sha256(f"mini|{t}".encode()).hexdigest()
    return sorted(t for ts in by.values() for t in sorted(ts, key=key)[:LME_PER_TYPE])


RULES = {"orca-bench": orca, "tau2-banking": tau2, "longmemeval": longmemeval}
# A mini run kept in a spec of its own: mini benchmark -> (full benchmark, the full benchmark's split it must be)
MINI_OF = {"swe-context-bench": ("swe-context-bench-full", "lite")}


def consistency():
    """Problems with the benchmarks' sizes, as strings; empty when every size agrees with the others."""
    out = []
    names = sorted(os.path.basename(p)[:-5] for p in glob.glob(os.path.join(specs.DIR, "benchmarks", "*.yaml")))
    for name in names:
        bench = specs.benchmark(name)
        have = specs.sizes(bench)
        if not have:
            out.append(f"{name}: runs at neither size")
        tasks = {}
        for n in have:
            s = specs.size(bench, n)
            try:
                tasks[n] = set(specs.tasks(bench, s["split"]))
            except specs.SpecError as e:
                out.append(f"{name} {n}: {e}")
            if not os.path.exists(os.path.join(specs.DIR, "arms", bench.get("arms", name), f"{s['baseline']}.yaml")):
                out.append(f"{name} {n}: no arm spec for its baseline {s['baseline']!r}")
        if len(tasks) == 2 and not tasks["mini"] <= tasks["full"]:
            out.append(f"{name}: the mini has tasks the full run doesn't")
        if name in MINI_OF:
            full_name, split = MINI_OF[name]
            full = specs.benchmark(full_name)
            if set(specs.tasks(bench, specs.size(bench, "mini")["split"])) != set(specs.tasks(full, split)):
                out.append(f"{name}: its mini isn't {full_name}'s {split} split")
            if full["baseline"] != bench["baseline"] or "mini" in specs.sizes(full) or "full" in have:
                out.append(f"{name} and {full_name}: one is the mini run and the other the full run, with one baseline")
    return out


def path(benchmark):
    return os.path.join(OUT, benchmark, "mini.txt")


def main(check=False):
    bad = 0
    for name, rule in RULES.items():
        ids = rule()
        full = set(specs.tasks(specs.benchmark(name)))
        assert set(ids) <= full, f"{name}: the mini has tasks outside the benchmark"
        p = path(name)
        if check:
            have = _lines(p) if os.path.exists(p) else None
            ok = have == ids
            bad += not ok
            print(f"{R.rel(p)}: {len(ids)} of {len(full)} tasks, " + ("matches its rule" if ok else "DOESN'T match its rule"))
        else:
            os.makedirs(os.path.dirname(p), exist_ok=True)
            with open(p, "w") as f:
                f.write("\n".join(ids) + "\n")
            print(f"wrote {R.rel(p)}: {len(ids)} of {len(full)} tasks")
    if check:
        problems = consistency()
        bad += len(problems)
        print("sizes: " + ("every benchmark's mini and full runs agree" if not problems else "\n  ".join([""] + problems)))
    return 1 if bad else 0
