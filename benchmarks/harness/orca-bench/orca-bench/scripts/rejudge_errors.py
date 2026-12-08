#!/usr/bin/env python3
"""Re-judge trials whose in-container judge call failed, from their saved reports.

For every trial under the job dirs whose verifier/reward-details.json holds an
`error` (and that has no successful rejudge/ yet), run the task's own
tests/check_prediction.py on verifier/report.md, writing rejudge/reward.json and
rejudge/reward-details.json. Same script, judge model and effort as the in-container verifier.

The judge goes through --base-url, which is OpenRouter (https://openrouter.ai/api/v1): every model call in these runs
goes through OpenRouter, which reports what each one cost. check_prediction.py picks openai/gpt-5.4 there. It runs
with `store` off, because OpenRouter refuses OpenAI's store: true, which only asks OpenAI to keep a copy and changes
no grade. rejudge/endpoint.txt records the endpoint; --redo re-judges trials whose re-judge went to another one (the
recorded runs judged at api.openai.com). Needs OPENAI_API_KEY: the endpoint's key.

    python rejudge_errors.py <job dir> [...] --tasks-dir tasks/orca-bench --base-url https://openrouter.ai/api/v1
                             [--python ORCA-bench/.venv/bin/python] [-j 8] [--redo]
"""
import argparse
import concurrent.futures as cf
import glob
import json
import os
import shutil
import subprocess


def load(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, json.JSONDecodeError):
        return None


def endpoint(trial):
    try:
        with open(os.path.join(trial, "rejudge", "endpoint.txt")) as f:
            return f.read().strip()
    except OSError:
        return "https://api.openai.com/v1"   # a re-judge from before endpoint.txt went there


def needs_rejudge(trial, base_url, redo=False):
    det = load(os.path.join(trial, "verifier", "reward-details.json"))
    if not det or not det.get("error"):
        return False
    re = load(os.path.join(trial, "rejudge", "reward-details.json"))
    return not re or bool(re.get("error")) or (redo and endpoint(trial) != base_url)


def script(T):
    """The task's check_prediction.py with `store` off, beside it."""
    src = os.path.join(T, "tests", "check_prediction.py")
    with open(src) as f:
        code = f.read()
    if '"store": True,' not in code:
        raise SystemExit(f"{src}: no store: True to turn off")
    dst = os.path.join(T, "tests", "check_prediction_store_off.py")
    with open(dst, "w") as f:
        f.write(code.replace('"store": True,', '"store": False,'))
    return dst


RETRY = ("Error code: 402", "Error code: 429", "Connection error", "Error code: 5")   # credit, rate, network, server


def rejudge(trial, tasks_dir, python, base_url, tries=6):
    """Judge once, again after a wait when the call failed for a reason that passes: OpenRouter refusing while the
    account's credit catches up with many calls at once (402), a rate limit, the network, the server."""
    import time
    for i in range(tries):
        got = rejudge_once(trial, tasks_dir, python, base_url)
        if not got[3] or not any(r in str(got[3]) for r in RETRY) or i == tries - 1:
            return got
        time.sleep(30 * (i + 1))


def rejudge_once(trial, tasks_dir, python, base_url):
    task = os.path.basename(trial.rstrip("/")).split("__")[0]
    T = os.path.join(tasks_dir, task)
    out = os.path.join(trial, "rejudge")
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out, exist_ok=True)
    report = os.path.join(trial, "verifier", "report.md")
    if not os.path.exists(report):
        open(report, "w").close()  # check_prediction scores a missing report as empty
    env = dict(os.environ, OPENAI_BASE_URL=base_url)
    with open(os.path.join(out, "endpoint.txt"), "w") as f:
        f.write(base_url)
    p = subprocess.run(
        [python, script(T),
         "--expected", os.path.join(T, "tests", "expected.json"),
         "--predictions", report,
         "--rubrics-dir", os.path.join(T, "tests", "rubrics"),
         "--reward", os.path.join(out, "reward.json"),
         "--details", os.path.join(out, "reward-details.json")],
        env=env, capture_output=True, text=True)
    det = load(os.path.join(out, "reward-details.json")) or {}
    return task, p.returncode, det.get("mode"), det.get("error"), load(os.path.join(out, "reward.json"))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("job_dirs", nargs="+")
    ap.add_argument("--tasks-dir", required=True)
    ap.add_argument("--python", default="ORCA-bench/.venv/bin/python")
    ap.add_argument("-j", type=int, default=8)
    ap.add_argument("--base-url", required=True, help="the judge's endpoint: https://openrouter.ai/api/v1")
    ap.add_argument("--redo", action="store_true", help="re-judge trials whose re-judge went to another endpoint")
    a = ap.parse_args()
    if not a.base_url.rstrip("/").startswith("https://openrouter.ai/"):
        raise SystemExit(f"the judge goes through OpenRouter (https://openrouter.ai/api/v1), not {a.base_url}")
    if not os.environ.get("OPENAI_API_KEY"):
        raise SystemExit("OPENAI_API_KEY is not set (the endpoint's key)")
    trials = [t for d in a.job_dirs for t in sorted(glob.glob(os.path.join(d, "*__*")))
              if os.path.isdir(t) and needs_rejudge(t, a.base_url, a.redo)]
    print(f"{len(trials)} trial(s) to re-judge")
    errors = 0
    with cf.ThreadPoolExecutor(a.j) as ex:
        for task, rc, mode, err, rew in ex.map(lambda t: rejudge(t, a.tasks_dir, a.python, a.base_url), trials):
            errors += bool(err)
            print(f"{task} rc={rc} mode={mode} reward={rew} {('ERROR ' + str(err)[:80]) if err else ''}")
    print(f"done; {errors} still failing")


if __name__ == "__main__":
    main()
