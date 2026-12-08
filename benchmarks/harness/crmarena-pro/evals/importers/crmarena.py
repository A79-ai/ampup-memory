"""CRMArena-Pro (B2B), the advice experiment: rows from results/crmarena-pro/<session>/raw/, which
evals/adapters/crmarena/advice_run.sh writes.

Two arms per session: `sql` (read-only SQL over CRMArena's SQLite) and `sql-memstore` (the same plus memstore's
`get_advice`, learned from rewarded SQL runs on other train questions). `correct` is token F1 >= 0.5 against the
gold answer, `exact` CRMArena's exact match. A split session's `sql` rows are the held session's answers to the
same questions (one SQL answer per question), so their traces point there.
"""
import glob
import json
import os

from evals import results as R

OUT = os.path.join(R.RESULTS, "crmarena-pro")
SPLIT = {"advice-haiku-held": "train-held-out", "advice-haiku-s20": "train-s20-eval", "advice-haiku-s50": "train-s50-eval"}


def _traces(raw):
    """idx -> the trace file under results/ that holds it (this session's, or the held session's)."""
    out = {}
    for d in (os.path.join(OUT, "advice-haiku-held", "raw"), raw):
        for p in glob.glob(os.path.join(d, "*_trace.jsonl")):
            arm = os.path.basename(p)[: -len("_trace.jsonl")]
            with open(p) as f:
                for line in f:
                    out[(arm.replace("sql_learn", "sql"), str(json.loads(line)["idx"]))] = R.rel(p)
    return out


def run():
    written = []
    for raw in sorted(glob.glob(os.path.join(OUT, "*", "raw"))):
        session = os.path.basename(os.path.dirname(raw))
        traces = _traces(raw)
        build = open(os.path.join(raw, "build.txt")).read().strip() if os.path.exists(os.path.join(raw, "build.txt")) else None
        for arm in ("sql", "sql-memstore"):
            p = os.path.join(raw, f"{arm}.jsonl")
            if not os.path.exists(p):
                continue
            rows = []
            with open(p) as f:
                for line in f:
                    x = json.loads(line)
                    idx = str(x["idx"])
                    rows.append(R.row(
                        benchmark="crmarena-pro", split=SPLIT.get(session, session), task=idx, unit=idx,
                        attrs={"type": x["task"], "gold": x["gt"], "answer": x["got"]},
                        arm=arm, build=build if arm == "sql-memstore" else None, model=f"openrouter/{x['model']}",
                        run=0, session=session,
                        metrics={"correct": float(x["ok"]), "f1": float(x["f1"]), "exact": float(x["exact"])},
                        grader={"rule": "token F1 >= 0.5 vs gold"},
                        cost_usd=x["cost"], tokens_in=x.get("prompt_tokens"), tokens_out=x.get("completion_tokens"),
                        steps=x["tool_calls"], latency_s=x["latency"], error=x["err"],
                        trace=traces.get((arm, idx)),
                        setup={"tools": ["sql"] + (["get_advice"] if arm == "sql-memstore" else []), "temperature": 0,
                               "max_turns": 30, "today": "2024-07-05"},
                        source={"importer": "crmarena", "path": R.rel(p)}))
            written.append((R.write(rows, "crmarena-pro", session, arm), len(rows)))
    return written
