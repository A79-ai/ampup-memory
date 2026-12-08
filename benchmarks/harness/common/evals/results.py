"""One results format for every benchmark: one JSON row per task x arm x run.

Rows live at results/<benchmark>/<group>/<arm>.jsonl. For a run made by the eval runner the group
is its session; for results imported from an earlier run it is the folder they came from.
evals/schema/result-row.schema.json describes every field.
"""
import glob
import json
import os

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RESULTS = os.path.join(ROOT, "results")
# Folders under results/ that hold no rows: SWE-ContextBench Full's historical attempts, the sources its
# memory is compiled from (experiences.jsonl). Sessions beside it grading those attempts (swe-context-history) do.
NOT_ROWS = {("swe-context-history", "full-v5")}

# Field order in each written row, so files diff cleanly.
FIELDS = ["benchmark", "split", "task", "unit", "attrs", "arm", "build", "model", "run", "session",
          "metrics", "grader", "cost_usd", "tokens_in", "tokens_out", "steps", "latency_s",
          "error", "retries", "trace", "setup", "source"]
REQUIRED = {"benchmark": str, "split": str, "task": str, "unit": str, "arm": str, "model": str,
            "run": int, "session": str, "metrics": dict}
OPTIONAL = {"attrs": dict, "build": str, "grader": dict, "cost_usd": (int, float), "tokens_in": int,
            "tokens_out": int, "steps": int, "latency_s": (int, float), "error": str, "retries": int,
            "trace": str, "setup": dict, "source": dict}


def row(**kw):
    """A row with every field present, in order; fields not given are null."""
    unknown = set(kw) - set(FIELDS)
    if unknown:
        raise ValueError(f"unknown fields: {sorted(unknown)}")
    r = {f: kw.get(f) for f in FIELDS}
    r["attrs"] = r["attrs"] or {}
    r["retries"] = r["retries"] or 0
    if r["unit"] is None:
        r["unit"] = r["task"]
    return r


def validate(r):
    """Problems with one row, as strings; empty when the row is valid."""
    out = [f"missing {k}" for k in REQUIRED if r.get(k) is None]
    out += [f"unknown field {k}" for k in r if k not in REQUIRED and k not in OPTIONAL]
    for k, t in {**REQUIRED, **OPTIONAL}.items():
        v = r.get(k)
        if v is not None and (not isinstance(v, t) or isinstance(v, bool) and t is int):
            out.append(f"{k} should be {t}, is {type(v).__name__}")
    for m, v in (r.get("metrics") or {}).items():
        if v is not None and (isinstance(v, bool) or not isinstance(v, (int, float))):
            out.append(f"metric {m} should be a number or null, is {type(v).__name__}")
    return out


def path(benchmark, group, arm):
    return os.path.join(RESULTS, benchmark, group, f"{arm}.jsonl")


def write(rows, benchmark, group, arm):
    """Write one arm's rows, sorted by task, run and model. Refuses rows that don't validate."""
    for r in rows:
        bad = validate(r)
        if bad:
            raise ValueError(f"{r.get('task')}: {'; '.join(bad)}")
    p = path(benchmark, group, arm)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "w") as f:
        for r in sorted(rows, key=lambda r: (r["task"], r["run"], r["model"])):
            f.write(json.dumps({k: r.get(k) for k in FIELDS}, ensure_ascii=False) + "\n")
    return p


def load(benchmark="*", group="*", arm="*"):
    """Rows matching the given benchmark, group and arm (glob patterns), each with its group added."""
    rows = []
    for p in sorted(glob.glob(path(benchmark, group, arm))):
        if tuple(os.path.relpath(p, RESULTS).split(os.sep)[:2]) in NOT_ROWS:
            continue
        g = os.path.basename(os.path.dirname(p))
        with open(p) as f:
            lines = f.read().split("\n")
        # A last line with no newline is a row whose write was cut off (a spot VM preempted mid-write): not a row.
        torn = lines.pop() if lines and lines[-1].strip() else None
        rows += [{**json.loads(line), "_group": g} for line in lines if line.strip()]
        if torn:
            try:
                rows.append({**json.loads(torn), "_group": g})
            except ValueError:
                pass
    return rows


def repair(p):
    """Drop a row whose write was cut off (no newline at the end of the file), so rows appended later stay whole;
    returns the bytes dropped."""
    if not os.path.exists(p):
        return 0
    with open(p, "rb") as f:
        b = f.read()
    if not b or b.endswith(b"\n"):
        return 0
    keep = b[: b.rfind(b"\n") + 1]
    with open(p, "wb") as f:
        f.write(keep)
    return len(b) - len(keep)


def rel(p):
    """A path relative to the repo root, as rows record it."""
    return os.path.relpath(os.path.abspath(p), ROOT)
