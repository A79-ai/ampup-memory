"""DolphinBench's own code, called from the adapter: run with the checkout's venv python, never imported by evals.

    python db_helper.py --release <checkout> cache
    python db_helper.py --release <checkout> prepare <run dir> <persona> <test id>
    python db_helper.py --release <checkout> grade <run dir> <persona> <test id>

- cache: reads and checks the release the way DolphinBench's runner does (`harness.submission.read_release`:
  every file against manifest.json), then keeps what each test needs (its spec, with the shared app state
  merged in, and its runtime entry) in a pickle of its own beside the checkout, keyed by the checkout's commit
  and manifest. Reading the whole release takes about 13 s; one test's pickle loads at once.
- prepare: writes a test's app state, tool configuration and call log with DolphinBench's
  `harness.runner.Runner._apps` for the tests phase, and prints the MCP server to start (command, args, env)
  with the dated request.
- grade: reads the app server's call log and grades it with the test's own checks
  (`graders.mechanical.grade_tool_trace`, with raise_on_judge_error as the runner sets it). The judge is
  whatever DOLPHINBENCH_JUDGE_BACKEND and AZURE_OPENAI_ENDPOINT name; the adapter points them at
  judge_shim.py. Prints the verdict and each check, with its judge conversation.

Nothing here changes DolphinBench's files or its grading.
"""
import argparse
import hashlib
import json
import pickle
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace


def cache_dir(root):
    commit = subprocess.run(["git", "-C", str(root), "rev-parse", "HEAD"], capture_output=True, text=True,
                            check=True).stdout.strip()
    manifest = hashlib.sha256((root / "manifest.json").read_bytes()).hexdigest()
    return root.parent / f"cache-{commit[:12]}-{manifest[:12]}"


def build_cache(root):
    from harness.submission import read_release
    rel = read_release(root)
    out = cache_dir(root)
    for persona, value in rel.items():
        (out / persona).mkdir(parents=True, exist_ok=True)
        runtime = value.get("runtime")
        for spec in value["tests"]:
            tid = str(spec["id"]).zfill(3)
            entry = None
            if runtime is not None:
                t = runtime["tests"][tid]
                entry = {"tests": {tid: t}, "workspaces": {t["workspace"]: runtime["workspaces"][t["workspace"]]},
                         "manifest": runtime["manifest"]}
            tmp = out / persona / f"{tid}.tmp"
            with tmp.open("wb") as f:
                pickle.dump({"spec": spec, "runtime": entry}, f)
            tmp.replace(out / persona / f"{tid}.pkl")
    return {p: {"sessions": len(v["sessions"]), "tests": len(v["tests"])} for p, v in rel.items()}


def load_test(root, persona, tid):
    path = cache_dir(root) / persona / f"{tid}.pkl"
    if not path.exists():
        raise SystemExit(f"no cached test {persona}/{tid}: run `db_helper.py --release {root} cache` first")
    with path.open("rb") as f:
        return pickle.load(f)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--release", required=True, type=Path)
    ap.add_argument("cmd", choices=["cache", "prepare", "grade"])
    ap.add_argument("args", nargs="*")
    a = ap.parse_args()
    root = a.release.resolve()
    sys.path.insert(0, str(root))
    if a.cmd == "cache":
        print(json.dumps(build_cache(root)))
        return
    run_dir, persona, tid = Path(a.args[0]).resolve(), a.args[1], a.args[2].zfill(3)
    test = load_test(root, persona, tid)
    spec = test["spec"]
    if a.cmd == "prepare":
        from harness.runner import Runner
        # Runner._apps reads only these attributes; a full Runner would also write DolphinBench's own run
        # identity, which this harness doesn't use.
        release = {persona: {"runtime": test["runtime"]}} if test["runtime"] is not None else {}
        me = SimpleNamespace(release=release, directory=run_dir, release_root=root, adapter=None)
        apps = Runner._apps(me, "tests", persona, tid, spec)
        print(json.dumps({"apps": apps, "message": spec["test"], "date": spec["narrative_anchor_date"],
                          "dated_message": f"[{spec['narrative_anchor_date']}] {spec['test']}"}))
        return
    from graders.mechanical import grade_tool_trace, load_tool_calls
    if spec["grade"]["type"] != "tool_trace":
        raise SystemExit(f"{persona}/{tid}: grade type {spec['grade']['type']}, not tool_trace")
    log = run_dir / "apps" / persona / tid / "calls.jsonl"
    calls = [{k: c[k] for k in ("tool", "args", "result") if k in c} for c in load_tool_calls(log)]
    config = json.loads(json.dumps(spec["grade"]["config"]))
    config["raise_on_judge_error"] = True
    # Each semantic check keeps its judge conversation in its detail (judge_messages, judge_settings).
    result = grade_tool_trace(calls, config, test_message=spec["test"])
    print(json.dumps({"passed": bool(result["passed"]), "passed_checks": result.get("passed_checks"),
                      "total_checks": result.get("total_checks"), "details": result["details"], "calls": calls},
                     default=str))


if __name__ == "__main__":
    main()
