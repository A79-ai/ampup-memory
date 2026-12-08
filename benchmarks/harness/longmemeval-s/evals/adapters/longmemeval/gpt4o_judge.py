"""test-1's judge, after the run: LongMemEval's official judge, GPT-4o through OpenRouter.

test-1 (results/longmemeval/test-1) ran on an adapter that judged each answer in the run (asrun_test1.py, beside this
file): LongMemEval's `get_anscheck_prompt`, sent to openai/gpt-4o-2024-08-06 on OpenRouter with at most 10 tokens at
temperature 0, the reply read as LongMemEval's evaluate_qa.py reads it ("yes" anywhere in it), and the judge's cost
added to the row's. This harness never calls a judge in the run (the row is left pending), so this module is that
same judge as a second step: every pending row of a session is judged and its row and trace rewritten.

    python3 -m evals.adapters.longmemeval.gpt4o_judge <benchmark> <session> [--workers N] [--redo]

e.g. `... gpt4o_judge longmemeval-test1 2026-12-07-test1`. The key is OpenRouter's, as the answerer's
(LLM_API_KEY, else OPENROUTER_API_KEY, else the file OPENROUTER_KEY_FILE names). A row whose answer couldn't be judged
stays pending.
"""
import argparse
import concurrent.futures as cf
import json
import os

from evals import results as R
from evals import specs
from evals.adapters.longmemeval import chat
from evals.adapters.longmemeval.codex_judge import PROMPT, _rows, _trace, correct, trace_prompt

MODEL = "openai/gpt-4o-2024-08-06"
MAX_TOKENS = 10


def judge_one(prompt, model=MODEL):
    try:
        text, u = chat(model, prompt, MAX_TOKENS, 0)
        return {"verdict": text.strip(), "correct": correct(text), "cost": u["cost"],
                "usage": {"input_tokens": u["in"], "output_tokens": u["out"]}}
    except Exception as e:   # one answer's failure is reported, the rest still judged
        return {"error": f"{type(e).__name__}: {str(e)[:300]}"}


def judge_session(bench, session, workers=16, redo=False, model=None, out=print):
    model = model or ((bench.get("judge") or {}).get("as_run") or {}).get("model") or MODEL
    rows = _rows(bench, session)
    todo = {}
    for r in (r for rs in rows.values() for r in rs):
        g = r.get("grader") or {}
        if r.get("trace") and (g.get("pending") or (redo and (r.get("metrics") or {}).get("correct") is not None)):
            todo[f"{r['arm']}|{r['run']}|{r['task']}"] = r
    if not todo:
        out(f"{bench['name']} · {session}: no answers to judge")
        return {}
    traces = {k: _trace(r) for k, r in todo.items()}
    out(f"judging {len(todo)} answers with LongMemEval's prompt through {model} on OpenRouter, {workers} at a time")
    with cf.ThreadPoolExecutor(max(1, workers)) as ex:
        futs = {k: ex.submit(judge_one, trace_prompt(r, traces[k]), model) for k, r in todo.items()}
        verdicts = {k: f.result() for k, f in futs.items()}
    judged = 0
    for k, r in todo.items():
        v = verdicts[k]
        if v.get("error"):
            out(f"  {k}: {v['error']}")
            continue
        t = traces[k]
        r["metrics"] = {**r["metrics"], "correct": float(v["correct"])}
        # as test-1's rows: the judge's cost is part of the row's
        r["cost_usd"] = round((r.get("cost_usd") or 0) + v["cost"], 6)
        r["grader"] = {"judge": model, "prompt": PROMPT, "verdict": v["verdict"], "usage": v["usage"],
                       "cost_usd": round(v["cost"], 6)}
        r["setup"] = {**(r.get("setup") or {}), "judge": model}
        t.update(verdict=v["verdict"], correct=v["correct"], judge=model)
        with open(os.path.join(R.ROOT, r["trace"]), "w") as f:
            json.dump(t, f, indent=1, ensure_ascii=False)
        judged += 1
    for arm in sorted({r["arm"] for r in todo.values()}):
        R.write(rows[arm], bench["name"], session, arm)
    out(f"  {judged} of {len(todo)} judged")
    return verdicts


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("benchmark")
    ap.add_argument("session")
    ap.add_argument("--workers", type=int, default=16)
    ap.add_argument("--redo", action="store_true", help="judge answered rows again too")
    a = ap.parse_args()
    judge_session(specs.benchmark(a.benchmark), a.session, a.workers, a.redo)


if __name__ == "__main__":
    main()
