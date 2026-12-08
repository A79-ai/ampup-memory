"""LongMemEval's official judge, after the run, on the laptop, through the Codex CLI.

The prompt is LongMemEval's own `get_anscheck_prompt` (judge.py), unchanged, and its reply is read as LongMemEval's
evaluate_qa.py reads it: correct when "yes" appears anywhere in the lowercased reply (`correct`). Only the model
call changes: the prompt goes to `codex exec -m <model>` (orca-bench/scripts/judge_codex.codex_call) on this
machine's ChatGPT sign-in, with no API key in its environment, at the spec's reasoning effort and with no output
schema, so the reply is free text as GPT-4o's was. evaluate_qa.py's own arguments (temperature 0, at most 10 tokens)
have no Codex equivalent.

The official judge model is GPT-4o (gpt-4o-2024-08-06); the ChatGPT sign-in serves Codex's models, so GPT-6.1 Sol
judges by default. That is a deviation from the benchmark's protocol, measured on recorded answers by `calibrate`:
compare arms within one judge.

- `judge_session`: a session's pending rows (or, with `redo`, every answered row) judged, their rows and traces
  rewritten (`python -m evals judge longmemeval --session S`, which `remote watch` runs).
- `calibrate`: a session's recorded answers judged again beside their recorded verdicts, which stay the rows' grade;
  the Codex verdicts go to `<session>/calibration/`, with agreement, Cohen's kappa and each arm's accuracy under both
  (`python -m evals judge longmemeval --session S --calibrate [--tasks mini]`).
- `judge_answer_files`: answer files of the recorded-run scripts (lme_mem0.py, lme_memstore.py), judged in place
  (`python3 -m evals.adapters.longmemeval judge-answers <file>...`).

Codex on a ChatGPT sign-in is flat-rate: a verdict's cost is 0, its tokens its usage.
"""
import collections
import concurrent.futures as cf
import importlib.util
import json
import os
import shutil
import statistics
import threading
import time

from evals import results as R
from evals.adapters.longmemeval.judge import get_anscheck_prompt

PROMPT = "LongMemEval get_anscheck_prompt"
OFFICIAL = "gpt-4o-2024-08-06"
CODEX_APP_BIN = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin"
_jc, _load = None, threading.Lock()


def judge_codex():
    """orca-bench/scripts/judge_codex.py, loaded by path: its codex_call is the one Codex call every judge makes."""
    global _jc
    with _load:   # judges run in threads: none may see the module half loaded
        if _jc is None:
            p = os.path.join(R.ROOT, "orca-bench", "scripts", "judge_codex.py")
            spec = importlib.util.spec_from_file_location("judge_codex", p)
            m = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(m)
            _jc = m
    return _jc


def codex_bin():
    """The `codex` on the PATH, else the ChatGPT app's."""
    return shutil.which("codex") or os.path.join(CODEX_APP_BIN, "codex")


def settings(bench, model=None, effort=None):
    """(model, effort) of the spec's judge: `judge: {model, via: codex, reasoning_effort}`. A judge that isn't
    `via: codex` would run in the run, which a run never does (specs.check_openrouter)."""
    j = bench.get("judge") or {}
    if j.get("via") != "codex" or not j.get("model"):
        raise SystemExit(f"{bench['name']}: its judge runs after the run through Codex; the spec's judge needs "
                         "`model` and `via: codex`")
    return model or j["model"], effort or j.get("reasoning_effort") or "high"


def correct(reply):
    """A judge's reply read as LongMemEval's evaluate_qa.py reads it: `'yes' in eval_response.lower()`."""
    return "yes" in (reply or "").strip().lower()


def prompt_of(qtype, question, gold, answer, abstention):
    return get_anscheck_prompt(qtype, question, gold, answer, abstention=abstention)


RATE_LIMITED = ("429", "too many requests", "rate limit", "usage limit")
WAITS = (30, 90, 240)   # seconds before each try again of a call the sign-in's rate limit refused


def judge_one(prompt, model, effort, codex=None, sleep=time.sleep):
    """{verdict, correct, usage, judge, effort} for one judge prompt, or {error}. A call the ChatGPT sign-in refused
    for its rate limit (Codex's own retries spent) is tried again after WAITS; any other failure once."""
    err = None
    for attempt in range(len(WAITS) + 1):
        try:
            text, usage = judge_codex().codex_call(prompt, model, effort, None, codex or codex_bin())
            return {"verdict": text.strip(), "correct": correct(text), "usage": usage_of(usage),
                    "judge": f"codex:{model}", "effort": effort}
        except Exception as e:   # one answer's failure is reported, the rest still judged
            err = f"{type(e).__name__}: {str(e)[:300]}"
            limited = any(s in err.lower() for s in RATE_LIMITED)
            if attempt == len(WAITS) or (not limited and attempt >= 1):
                break
            sleep(WAITS[attempt] if limited else 5)
    return {"error": err}


def usage_of(u):
    u = u or {}
    return {k: u[k] for k in ("input_tokens", "cached_input_tokens", "output_tokens", "reasoning_output_tokens")
            if u.get(k) is not None}


def judge_many(prompts, model, effort, workers=16, done=None):
    """{key: verdict} for {key: prompt}, `workers` Codex calls at a time; `done(key, verdict)` as each one lands."""
    out = {}
    with cf.ThreadPoolExecutor(max(1, workers)) as ex:
        futs = {ex.submit(judge_one, p, model, effort): k for k, p in prompts.items()}
        for f in cf.as_completed(futs):
            out[futs[f]] = f.result()
            if done:
                done(futs[f], out[futs[f]])
    return out


def _trace(r):
    with open(os.path.join(R.ROOT, r["trace"])) as f:
        return json.load(f)


def trace_prompt(r, t=None):
    """The judge prompt of a row's answer, from its trace: the question, its type and gold answer as the run read
    them from the dataset, and the answer."""
    t = t or _trace(r)
    return prompt_of(t["type"], t["question"], t["gold"], t["answer"], r["task"].endswith("_abs"))


def _rows(bench, session):
    rows = collections.defaultdict(list)
    for r in R.load(bench["name"], session):
        r.pop("_group", None)
        rows[r["arm"]].append(r)
    if not rows:
        raise SystemExit(f"no rows in {R.rel(os.path.join(R.RESULTS, bench['name'], session))}")
    return rows


def judge_session(bench, session, workers=16, model=None, redo=False, out=print, effort=None):
    """Judge a session's answers on this machine through Codex and rewrite its rows and traces: every pending row,
    and with `redo` every answered row, however it was judged (to compare judges without rewriting, `calibrate`).
    A row whose answer couldn't be judged stays pending."""
    model, effort = settings(bench, model, effort)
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
    out(f"judging {len(todo)} answers with LongMemEval's prompt through codex:{model} ({effort}), {workers} at a time")
    verdicts = judge_many({k: trace_prompt(r, traces[k]) for k, r in todo.items()}, model, effort, workers)
    judged = changed = 0
    for k, r in todo.items():
        v = verdicts[k]
        if v.get("error"):
            out(f"  {k}: {v['error']}")
            continue
        g, t = r.get("grader") or {}, traces[k]
        before = None if g.get("pending") else {"judge": g.get("judge"), "verdict": g.get("verdict"),
                                                "correct": r["metrics"].get("correct")}
        r["metrics"] = {**r["metrics"], "correct": float(v["correct"])}
        r["grader"] = {"judge": v["judge"], "effort": effort, "prompt": PROMPT, "verdict": v["verdict"],
                       "usage": v["usage"], "cost_usd": 0.0, **({"replaces": before} if before else {})}
        r["setup"] = {**(r.get("setup") or {}), "judge": v["judge"]}
        t.update(verdict=v["verdict"], correct=v["correct"], judge=v["judge"])
        with open(os.path.join(R.ROOT, r["trace"]), "w") as f:
            json.dump(t, f, indent=1, ensure_ascii=False)
        judged += 1
        changed += before is not None and before["correct"] != r["metrics"]["correct"]
    for arm in sorted({r["arm"] for r in todo.values()}):
        R.write(rows[arm], bench["name"], session, arm)
    out(f"  {judged} of {len(todo)} judged" + (f"; {changed} changed verdict" if changed else ""))
    return verdicts


# --- calibration: the Codex judge beside the recorded one -----------------------------------------------------


def kappa(pairs):
    """Cohen's kappa of two raters' yes/no labels, [(a, b), ...]."""
    n = len(pairs)
    if not n:
        return None
    po = sum(a == b for a, b in pairs) / n
    pa, pb = sum(a for a, _ in pairs) / n, sum(b for _, b in pairs) / n
    pe = pa * pb + (1 - pa) * (1 - pb)
    return 1.0 if pe == 1 else (po - pe) / (1 - pe)


def calibration_path(bench, session, model, effort, split):
    d = os.path.join(R.RESULTS, bench["name"], session, "calibration")
    return os.path.join(d, f"codex-{model}-{effort}.{split}.jsonl")


def calibrate(bench, session, split="mini", workers=16, model=None, effort=None, out=print):
    """Judge a session's recorded answers again through Codex, beside the verdicts they were graded with, which stay
    the rows' grade. One line per answer goes to <session>/calibration/codex-<model>-<effort>.<split>.jsonl (judged
    lines are kept, so a stopped calibration resumes), and the agreement to the .summary.json beside it."""
    from evals import specs
    model, effort = settings(bench, model, effort)
    ids = set(specs.tasks(bench, split))
    rows = [r for rs in _rows(bench, session).values() for r in rs
            if r["task"] in ids and r.get("trace") and (r.get("metrics") or {}).get("correct") is not None]
    path = calibration_path(bench, session, model, effort, split)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    have = {}
    if os.path.exists(path):
        with open(path) as f:
            for line in f:
                if line.strip():
                    c = json.loads(line)
                    have[(c["arm"], c["run"], c["task"])] = c
    todo = {(r["arm"], r["run"], r["task"]): r for r in rows if (r["arm"], r["run"], r["task"]) not in have}
    out(f"{bench['name']} · {session} · {split}: {len(rows)} recorded answers, {len(todo)} to judge with "
        f"codex:{model} ({effort}), {workers} at a time")
    traces = {k: _trace(r) for k, r in todo.items()}
    bad, lock = [], threading.Lock()

    with open(path, "a") as f:
        def done(k, v):   # each verdict is written as it lands, so a stopped calibration loses none
            r = todo[k]
            with lock:
                if v.get("error"):
                    bad.append(k)
                    out(f"  {'|'.join(map(str, k))}: {v['error']}")
                    return
                g = r.get("grader") or {}
                c = {"arm": r["arm"], "run": r["run"], "task": r["task"], "type": traces[k]["type"],
                     "abstention": r["task"].endswith("_abs"),
                     "recorded": {"judge": g.get("judge"), "verdict": g.get("verdict"),
                                  "correct": r["metrics"]["correct"]},
                     "codex": {x: v[x] for x in ("judge", "effort", "verdict", "correct", "usage")}}
                have[k] = c
                f.write(json.dumps(c, ensure_ascii=False) + "\n")
                f.flush()
        judge_many({k: trace_prompt(r, traces[k]) for k, r in todo.items()}, model, effort, workers, done)
    bad = len(bad)
    with open(path + ".tmp", "w") as f:   # in order of arm, run and question
        f.write("".join(json.dumps(have[k], ensure_ascii=False) + "\n" for k in sorted(have)))
    os.replace(path + ".tmp", path)
    s = summarize(list(have.values()), bench["baseline"])
    s.update(session=session, split=split, rows=len(rows), failed=bad, file=R.rel(path))
    with open(path[:-len(".jsonl")] + ".summary.json", "w") as f:
        json.dump(s, f, indent=1)
        f.write("\n")
    out(render(s))
    return s


def summarize(lines, baseline="none"):
    """Agreement between the recorded and the Codex verdicts, overall, per arm and per question type, and each arm's
    accuracy under both judges, with its difference from the baseline arm under each."""
    def block(ls):
        pairs = [(bool(c["recorded"]["correct"]), bool(c["codex"]["correct"])) for c in ls]
        n = len(pairs)
        return {"n": n, "agree": sum(a == b for a, b in pairs), "agreement": sum(a == b for a, b in pairs) / n if n else None,
                "kappa": kappa(pairs), "recorded_yes_codex_no": sum(a and not b for a, b in pairs),
                "recorded_no_codex_yes": sum(b and not a for a, b in pairs),
                "accuracy_recorded": statistics.fmean(a for a, _ in pairs) if n else None,
                "accuracy_codex": statistics.fmean(b for _, b in pairs) if n else None}
    by_arm = collections.defaultdict(list)
    by_type = collections.defaultdict(list)
    for c in lines:
        by_arm[c["arm"]].append(c)
        by_type[c["type"]].append(c)
    arms = {a: block(ls) for a, ls in sorted(by_arm.items())}
    base = arms.get(baseline)
    for a, b in arms.items():
        b["shift"] = b["accuracy_codex"] - b["accuracy_recorded"]
        if base and a != baseline:
            b[f"vs_{baseline}_recorded"] = b["accuracy_recorded"] - base["accuracy_recorded"]
            b[f"vs_{baseline}_codex"] = b["accuracy_codex"] - base["accuracy_codex"]
    judges = sorted({c["recorded"]["judge"] or "?" for c in lines}), sorted({c["codex"]["judge"] for c in lines})
    return {"recorded_judge": judges[0], "codex_judge": judges[1], "baseline": baseline, "overall": block(lines),
            "arms": arms, "types": {t: block(ls) for t, ls in sorted(by_type.items())}}


def render(s):
    pct = lambda v: "–" if v is None else f"{100 * v:.1f}%"   # noqa: E731
    pts = lambda v: "–" if v is None else f"{100 * v:+.1f}"   # noqa: E731
    o, base = s["overall"], s["baseline"]
    lines = [f"calibration: {', '.join(s['recorded_judge'])} (recorded) vs {', '.join(s['codex_judge'])}, "
             f"{o['n']} answers: agreement {pct(o['agreement'])}, kappa {o['kappa']:.3f}; recorded yes/Codex no "
             f"{o['recorded_yes_codex_no']}, recorded no/Codex yes {o['recorded_no_codex_yes']}",
             f"  {'arm':<11} {'n':>4} {'agree':>7} {'kappa':>6}  {'recorded':>8} {'codex':>7} {'shift':>6}  "
             f"{'vs ' + base + ' (rec → codex)':>24}"]
    for a, b in s["arms"].items():
        vs = "" if f"vs_{base}_recorded" not in b else f"{pts(b[f'vs_{base}_recorded'])} → {pts(b[f'vs_{base}_codex'])}"
        lines.append(f"  {a:<11} {b['n']:>4} {pct(b['agreement']):>7} {b['kappa']:>6.3f}  {pct(b['accuracy_recorded']):>8} "
                     f"{pct(b['accuracy_codex']):>7} {pts(b['shift']):>6}  {vs:>24}")
    return "\n".join(lines)


# --- the recorded-run scripts' answer files ----------------------------------------------------------------


def judge_answer_files(paths, model="gpt-6.1-sol", effort="high", workers=16, redo=False, out=print):
    """Judge answer files written by lme_mem0.py or lme_memstore.py (one JSON row per question: qid, type, gold,
    answer, question, and `correct` null until judged) in place, through Codex. A row without its question text
    reads it from the dataset."""
    for p in paths:
        with open(p) as f:
            rows = [json.loads(line) for line in f if line.strip()]
        todo = {i: r for i, r in enumerate(rows) if redo or r.get("correct") is None}
        if not todo:
            out(f"{p}: nothing to judge")
            continue
        if any("question" not in r for r in todo.values()):
            from evals.adapters import longmemeval as L
            qs = L.questions()
            for r in todo.values():
                r.setdefault("question", qs[r["qid"]]["question"])
        prompts = {i: prompt_of(r["type"], r["question"], r["gold"], r["answer"], r["qid"].endswith("_abs"))
                   for i, r in todo.items()}
        verdicts = judge_many(prompts, model, effort, workers)
        n = 0
        for i, v in verdicts.items():
            if v.get("error"):
                out(f"  {p}: {rows[i]['qid']}: {v['error']}")
                continue
            rows[i].update(correct=v["correct"], verdict=v["verdict"], judge=v["judge"], judge_effort=effort,
                           judge_usage=v["usage"], judge_cost=0.0)
            n += 1
        tmp = p + ".tmp"
        with open(tmp, "w") as f:
            f.write("".join(json.dumps(r) + "\n" for r in rows))
        os.replace(tmp, p)
        done = [r for r in rows if r.get("correct") is not None]
        out(f"{p}: {n} of {len(todo)} judged; accuracy {100 * sum(map(bool, (r['correct'] for r in done))) / max(1, len(done)):.1f}% "
            f"of {len(done)} judged ({len(rows) - len(done)} pending)")
