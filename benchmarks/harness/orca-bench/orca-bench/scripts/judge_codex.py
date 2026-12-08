#!/usr/bin/env python3
"""Grade ORCA-bench trials on this machine, with each task's own tests/check_prediction.py, its judge calls made
through the Codex CLI.

The task's grader runs unchanged: its prompt, rubrics, output schema and scoring. Only its one judge call
(`async_call_llm_judge`) is replaced: the same prompt and schema go to `codex exec -m <model> --output-schema` at the
same reasoning effort, on this machine's Codex sign-in.
- A ChatGPT sign-in serves Codex's own models, not GPT-5.4, the grader's default; --model names which one judges.
- Nothing reaches OpenAI's API: the grader's OpenAI client points at a closed local port.

For each trial it writes rejudge/reward.json, rejudge/reward-details.json and rejudge/endpoint.txt (`codex:<model>`),
which the importer reads in place of the in-container verifier's verdict. A trial already graded by the same model is
skipped unless --redo.

It then adds the strict grade (strict_judge.py: expected causes found at the right time, and no other cause claimed),
one more call to the same judge, in rejudge/strict.json; --no-strict leaves it out, and --strict-only adds it to
trials already graded without grading them again.

    python judge_codex.py <trial dir or job dir> [...] --tasks-dir <ORCA-bench task packages> [--model gpt-6.1-sol]
                          [--python <a Python with the grader's dependencies>] [-j 24] [--redo]
"""
import argparse
import asyncio
import concurrent.futures as cf
import glob
import importlib.util
import json
import os
import subprocess
import sys
import tempfile

DEAD = "http://127.0.0.1:9/v1"   # the grader's OpenAI client is built, and pointed nowhere


def codex_call(prompt, model, effort, schema, codex="codex", timeout=1800, instructions=None):
    """(text, usage) of one `codex exec` answering `prompt` under `schema`. `instructions`, a grader's system prompt
    where it has one (τ²-bench's NL-assertion judge), goes in as Codex's developer instructions."""
    with tempfile.TemporaryDirectory() as d:
        cmd = [codex, "exec", "-m", model, "-c", f"model_reasoning_effort={effort or 'high'}", "--json",
               "--skip-git-repo-check", "--ephemeral", "-s", "read-only", "-C", d]
        if instructions:
            cmd += ["-c", f"developer_instructions={json.dumps(instructions, ensure_ascii=False)}"]   # a TOML string too
        if schema is not None:
            path = os.path.join(d, "schema.json")
            with open(path, "w") as f:
                json.dump(schema, f)
            cmd += ["--output-schema", path]
        # no API key reaches Codex (a grader may have set one): it answers on this machine's ChatGPT sign-in
        env = {k: v for k, v in os.environ.items() if not k.endswith("_API_KEY")}
        r = subprocess.run(cmd + ["-"], input=prompt, capture_output=True, text=True, timeout=timeout, env=env)
    text, usage, err = None, None, None
    for line in r.stdout.splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            continue
        if e.get("type") == "item.completed" and (e.get("item") or {}).get("type") == "agent_message":
            text = e["item"].get("text")
        elif e.get("type") == "turn.completed":
            usage = e.get("usage")
        elif e.get("type") in ("error", "turn.failed"):
            err = str(e.get("message") or e.get("error"))[:500]
    if text is None:
        raise RuntimeError(err or f"codex exited {r.returncode}: {r.stderr.strip()[-300:]}")
    return text, usage


def tests_of(trial, tasks_dir):
    task = os.path.basename(trial.rstrip("/")).split("__")[0].split("-", 1)[0]
    return os.path.join(tasks_dir, task, "tests")


def strict_one(trial, tasks_dir, model, codex):
    """The strict grade (strict_judge.py) of a trial the benchmark's grader has graded, with the same judge."""
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import strict_judge
    strict_judge.grade(trial, tests_of(trial, tasks_dir),
                       lambda prompt, schema: codex_call(prompt, model, "high", schema, codex))


def grade_one(trial, tasks_dir, model, codex):
    """Run the task's grader on the trial's report, in this process, with the Codex judge."""
    tests = tests_of(trial, tasks_dir)
    spec = importlib.util.spec_from_file_location("check_prediction", os.path.join(tests, "check_prediction.py"))
    grader = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(grader)

    async def judge_call(client, prompt, model_=None, reasoning_effort=None, output_schema=None, **_):
        text, u = await asyncio.to_thread(codex_call, prompt, model, reasoning_effort, output_schema, codex)
        u = u or {}
        usage = {"input_tokens": u.get("input_tokens"), "output_tokens": u.get("output_tokens"),
                 "input_tokens_details": {"cached_tokens": u.get("cached_input_tokens") or 0},
                 "output_tokens_details": {"reasoning_tokens": u.get("reasoning_output_tokens") or 0},
                 "via": f"codex:{model}"}
        return text, None, usage

    grader.async_call_llm_judge = judge_call
    out = os.path.join(trial, "rejudge")
    os.makedirs(out, exist_ok=True)
    report = os.path.join(trial, "verifier", "report.md")
    if not os.path.exists(report):
        os.makedirs(os.path.dirname(report), exist_ok=True)
        open(report, "w").close()  # the grader scores a missing report as empty
    with open(os.path.join(out, "endpoint.txt"), "w") as f:
        f.write(f"codex:{model}")
    os.environ.update(OPENAI_API_KEY="unused-codex-judges", OPENAI_BASE_URL=DEAD)
    sys.argv = ["check_prediction.py", "--expected", os.path.join(tests, "expected.json"), "--predictions", report,
                "--rubrics-dir", os.path.join(tests, "rubrics"), "--model", model, "--effort", "high",
                "--reward", os.path.join(out, "reward.json"), "--details", os.path.join(out, "reward-details.json")]
    asyncio.run(grader.main())


def graded(trial, model):
    try:
        with open(os.path.join(trial, "rejudge", "endpoint.txt")) as f:
            if f.read().strip() != f"codex:{model}":
                return False
        with open(os.path.join(trial, "rejudge", "reward-details.json")) as f:
            return not json.load(f).get("error")
    except (OSError, ValueError):
        return False


def trials_of(paths):
    out = []
    for p in paths:
        out += [p] if "__" in os.path.basename(p.rstrip("/")) else sorted(glob.glob(os.path.join(p, "*__*")))
    # a trial the agent never finished has nothing to grade
    return [t for t in out if os.path.isdir(t) and os.path.exists(os.path.join(t, "result.json"))]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("paths", nargs="+")
    ap.add_argument("--tasks-dir", required=True)
    ap.add_argument("--model", default="gpt-6.1-sol")
    ap.add_argument("--python", default=sys.executable)
    ap.add_argument("--codex", default="codex")
    ap.add_argument("-j", type=int, default=24)
    ap.add_argument("--redo", action="store_true")
    ap.add_argument("--no-strict", action="store_true", help="leave out the strict grade (strict_judge.py)")
    ap.add_argument("--strict-only", action="store_true", help="add the strict grade to trials already graded")
    ap.add_argument("--one", action="store_true", help=argparse.SUPPRESS)   # grade one trial in this process
    ap.add_argument("--strict", action="store_true", help=argparse.SUPPRESS)  # with --one: the strict grade too
    a = ap.parse_args()
    if a.one:
        if not a.strict_only:
            grade_one(a.paths[0], a.tasks_dir, a.model, a.codex)
        if a.strict and graded(a.paths[0], a.model):
            strict_one(a.paths[0], a.tasks_dir, a.model, a.codex)
        return
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import strict_judge
    every = trials_of(a.paths)
    if a.strict_only:
        todo = [t for t in every if graded(t, a.model) and (a.redo or not strict_judge.graded(t))]
    else:
        todo = [t for t in every if a.redo or not graded(t, a.model)
                or (not a.no_strict and not strict_judge.graded(t))]
    print(f"{len(todo)} trial(s) to grade with codex:{a.model}{'' if a.no_strict else ', strict grade too'}", flush=True)

    def run(t):
        # each in its own process: the grader is imported fresh, and its asyncio loop is its own
        only = a.strict_only or (not a.redo and graded(t, a.model))   # graded already: the strict grade alone
        r = subprocess.run([a.python, os.path.abspath(__file__), t, "--one", "--tasks-dir", a.tasks_dir, "--model", a.model,
                            "--codex", a.codex] + ([] if a.no_strict else ["--strict"])
                           + (["--strict-only"] if only else []), capture_output=True, text=True)
        det = {}
        try:
            with open(os.path.join(t, "rejudge", "reward-details.json")) as f:
                det = json.load(f)
        except (OSError, ValueError):
            pass
        err = det.get("error") or (r.stderr.strip()[-200:] if r.returncode else None)
        if not err and not a.no_strict and not strict_judge.graded(t):
            err = f"no strict grade: {r.stderr.strip()[-200:]}"
        return t, r.returncode, err

    bad = 0
    with cf.ThreadPoolExecutor(a.j) as ex:
        for t, rc, err in ex.map(run, todo):
            bad += bool(err)
            if err:
                print(f"{os.path.basename(t)} rc={rc} ERROR {str(err)[:160]}", flush=True)
    print(f"done; {len(todo) - bad} graded, {bad} failed", flush=True)


if __name__ == "__main__":
    main()
