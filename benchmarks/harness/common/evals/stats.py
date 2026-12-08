"""Statistics over result rows: per-task pooling, summaries and paired comparisons.

A paired comparison uses only the tasks both arms scored. Runs of the same task are averaged
first, so an arm run twice counts each task once. Within a session, the report and `compare` first keep only the task
runs every compared arm scored (common_cells), so a failed run is left out of every arm alike. The interval is a bootstrap over the benchmark's
resampling unit (the row's `unit`: the task, or the incident on ORCA-bench, where about eight tasks
share one), and the p-value is an exact two-sided sign test over the tasks where the arms differ.
With one run per task and the default seed this reproduces orca-bench/scripts/paired_compare.py.
"""
import math
import random
import statistics

ROW_FIELDS = {"cost_usd", "tokens_in", "tokens_out", "steps", "latency_s"}


def matches(r, where):
    """True when a row's attrs (or task, split, model) match every key of `where`; a list means any of."""
    for k, want in (where or {}).items():
        have = r[k] if k in ("task", "split", "model", "session") else r["attrs"].get(k)
        if have not in (want if isinstance(want, list) else [want]):
            return False
    return True


def value(r, metric):
    v = r.get(metric) if metric in ROW_FIELDS else r["metrics"].get(metric)
    return None if v is None else float(v)


def pooled(rows, metric, where=None, tasks=None):
    """task -> {unit, value (mean over runs), runs, sessions}, for rows with a value for `metric`."""
    acc = {}
    for r in rows:
        v = value(r, metric)
        if v is None or not matches(r, where) or (tasks is not None and r["task"] not in tasks):
            continue
        a = acc.setdefault(r["task"], {"unit": r["unit"], "vals": [], "sessions": set()})
        a["vals"].append(v)
        a["sessions"].add(r["session"])
    return {t: {"unit": a["unit"], "value": sum(a["vals"]) / len(a["vals"]), "runs": len(a["vals"]),
                "sessions": a["sessions"]} for t, a in acc.items()}


def common_cells(row_sets, metric, where=None):
    """{(task, run)} every one of `row_sets` (one per arm) has a value for `metric` in: the task runs every compared arm
    completed. Comparing arms on these alone scores them all on the same tasks with the same runs, so an arm's failed
    or missing runs (an infrastructure failure, evals/infra.py) neither count against it nor tilt it."""
    cells = None
    for rows in row_sets:
        got = {(r["task"], r["run"]) for r in rows if value(r, metric) is not None and matches(r, where)}
        cells = got if cells is None else cells & got
    return cells or set()


def on_cells(rows, cells):
    """The rows of the given task runs."""
    return [r for r in rows if (r["task"], r["run"]) in cells]


def summary(rows, metric, agg="mean", where=None, tasks=None):
    """One number over the pooled tasks: mean, sum, median or n."""
    vals = [p["value"] for p in pooled(rows, metric, where, tasks).values()]
    if not vals:
        return None
    if agg == "n":
        return len(vals)
    return {"mean": statistics.fmean, "sum": math.fsum, "median": statistics.median}[agg](vals)


def sign_test(wins, losses):
    """Exact two-sided sign test."""
    n = wins + losses
    if not n:
        return 1.0
    return min(1.0, 2 * sum(math.comb(n, j) for j in range(min(wins, losses) + 1)) / 2 ** n)


def paired(base_rows, arm_rows, metric, where=None, tasks=None, iters=4000, seed=7, level=0.95):
    """Arm minus base on the tasks both scored, with a two-sided `level` interval (95% unless a multiplicity rule
    asks for more) and a sign test."""
    a = pooled(base_rows, metric, where, tasks)
    b = pooled(arm_rows, metric, where, tasks)
    shared = sorted(a.keys() & b.keys())
    if not shared:
        return None
    by = {}
    for t in shared:
        by.setdefault(a[t]["unit"], []).append(b[t]["value"] - a[t]["value"])
    units = list(by)
    rng = random.Random(seed)
    boots = []
    for _ in range(iters):
        sample = [rng.choice(units) for _ in units]
        boots.append(sum(d for u in sample for d in by[u]) / sum(len(by[u]) for u in sample))
    boots.sort()
    diffs = [d for u in units for d in by[u]]
    wins, losses = sum(d > 0 for d in diffs), sum(d < 0 for d in diffs)
    sa = set().union(*(a[t]["sessions"] for t in shared))
    sb = set().union(*(b[t]["sessions"] for t in shared))
    return {"n": len(shared), "units": len(units),
            "base": sum(a[t]["value"] for t in shared) / len(shared),
            "arm": sum(b[t]["value"] for t in shared) / len(shared),
            "diff": sum(diffs) / len(shared), "lo": boots[round((1 - level) / 2 * iters)],
            "hi": boots[round((1 + level) / 2 * iters) - 1], "level": level,
            "wins": wins, "losses": losses, "p": sign_test(wins, losses),
            "base_sessions": sorted(sa), "arm_sessions": sorted(sb), "same_session": sa == sb and len(sa) == 1}
