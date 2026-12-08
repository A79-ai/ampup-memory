"""DolphinBench's advice (the aip-advice arm), learned as ORCA-bench advice-1 learned it.

memstore learns advice from the agent's own graded practice runs: `record_run`'s task, a condensed trace and the
outcome, and `reward_run`'s +1 or -1 with a reason naming what the checks expected. `memstore advice` sorts the
runs into situations and writes a note per situation with Claude Opus 5.5. `get_advice` then routes a new request
to its note with Claude Haiku 5.5.

    python3 -m evals.adapters.dolphinbench.advice folds [--check]        # evals/splits/dolphinbench/folds.json
    python3 -m evals.adapters.dolphinbench.advice runs <session> <arm> <out>
    python3 -m evals.adapters.dolphinbench.advice learn <out>            # MEMSTORE_BIN, OPENROUTER_API_KEY
    python3 -m evals.adapters.dolphinbench.advice route <out> [--split mini]
    python3 -m evals.adapters.dolphinbench.advice show <session> <arm> <task>

- **Per persona, in two folds.** Each persona is its own user, so its advice is learned from its own runs only.
  Its 200 tests are dealt into two folds that share no load-bearing fact and no message any of those facts rests
  on, so advice learned from one fold's runs (whose reasons name what the checks expected) can't carry another
  fold's answer. Each test is served the note learned from the other fold's runs.
- **One `serve --local` store per persona and fold**, as advice-1 used. The workspace's answer log, where runs and
  rewards are kept, is read on main only, so two folds can't share a workspace branch. The served notes are saved
  per test (`served/<task>.md`), and the arm reads them as the session's first context, with the AIP procedure
  `get_advice` gives from the build's goal branch.
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import time
import urllib.request

import yaml

from evals import results as R
from evals.adapters import dolphinbench as D

# DOLPHINBENCH_FOLDS: another folds file, such as the climb's split written as folds (climb.py `folds`).
FOLDS = os.environ.get("DOLPHINBENCH_FOLDS") or os.path.join(R.ROOT, "evals", "splits", "dolphinbench", "folds.json")
MAX_TRACE = 18000        # memstore keeps a run's trace to 20,000 characters
MAX_REASON = 500        # memstore's cap on a reward's reason
LEARN_MODEL = "anthropic/claude-opus-5.5"
NO_ADVICE = "(no advice for this request)"


# --- folds ---------------------------------------------------------------------------------------------------

def _facts(persona):
    with open(os.path.join(D.RELEASE, "registry", "personas", persona, "facts.yaml")) as f:
        d = yaml.safe_load(f)
    facts = d.get("facts") if isinstance(d, dict) else d
    facts = list(facts.values()) if isinstance(facts, dict) else facts
    return {str(f["id"]): {str(s).zfill(6) for s in f.get("source_session_ids") or []} for f in facts}


def _load_bearing(persona, n):
    with open(os.path.join(D.RELEASE, "tests", persona, f"{n:03d}.yaml")) as f:
        return [str(x) for x in yaml.safe_load(f).get("load_bearing_facts") or []]


def folds():
    """{task: 1|2}: per persona, tests joined when they share a load-bearing fact or a message one rests on, the
    groups dealt largest first to the smaller fold."""
    out = {}
    for p in D.PERSONAS:
        src = _facts(p)
        parent = {n: n for n in range(1, 201)}

        def find(x):
            while parent[x] != x:
                parent[x] = parent[parent[x]]
                x = parent[x]
            return x
        owner = {}
        for n in range(1, 201):
            for f in _load_bearing(p, n):
                for key in [("fact", f), *(("message", s) for s in src.get(f, ()))]:
                    if key in owner:
                        parent[find(n)] = find(owner[key])
                    else:
                        owner[key] = n
        groups = {}
        for n in range(1, 201):
            groups.setdefault(find(n), []).append(n)
        size = {1: 0, 2: 0}
        for g in sorted(groups.values(), key=lambda g: (-len(g), g[0])):
            k = 1 if size[1] <= size[2] else 2
            size[k] += len(g)
            for n in g:
                out[D.task_id(p, n)] = k
    return out


def check_folds(f):
    """Problems: a fact or a message shared by two folds of a persona."""
    bad = []
    for p in D.PERSONAS:
        src = _facts(p)
        seen = {}
        for n in range(1, 201):
            k = f[D.task_id(p, n)]
            for fact in _load_bearing(p, n):
                for key in [("fact", fact), *(("message", s) for s in src.get(fact, ()))]:
                    if seen.setdefault(key, k) != k:
                        bad.append(f"{p}: {key[0]} {key[1]} is in both folds")
    return bad


# --- practice runs -------------------------------------------------------------------------------------------

def _cut(s, n):
    s = s if isinstance(s, str) else json.dumps(s, ensure_ascii=False)
    return s if len(s) <= n else s[: n - 1] + "…"


def condense(trace):
    """The agent's steps: each tool call with its arguments and the start of what it returned. The final answer is
    the outcome, not the trace. A long run keeps its last steps."""
    out = []
    for c in trace["tool_calls"]:
        if c["server"] == "shell":
            out.append(f"[{len(out) + 1}] shell: {_cut(c['arguments'].get('command'), 300)}")
            continue
        out.append(f"[{len(out) + 1}] {c['server']}.{c['tool']}({_cut(c['arguments'], 600)})"
                   f" -> {_cut(c.get('result') or c.get('error') or '', 300)}")
    text = "\n".join(out)
    while len(text) > MAX_TRACE:
        out = out[1:]
        text = "(earlier steps left out)\n" + "\n".join(out)
    return text or "(no tool calls)"


def _expected(a):
    """What one check wanted, in words."""
    what = a.get("criterion") or (f"= {json.dumps(a['value'], ensure_ascii=False)}" if "value" in a else
                                  f"includes {json.dumps(a['values'], ensure_ascii=False)}" if "values" in a else
                                  a.get("type", "check"))
    where = ".".join(x for x in (a.get("tool"), a.get("path")) if x)
    return f"{where}: {what}" if where else str(what)


def verdict(trace):
    """(reward, reason): +1 when every check passed, else -1, naming what each failed check expected (within
    memstore's 500 characters, the failed checks share them)."""
    g = trace["grade"]
    details = g.get("details") or []
    if g["passed"]:
        return 1, _cut("Right: every check passed: " + "; ".join(_expected(d.get("assertion") or {}) for d in details),
                       MAX_REASON)
    failed = [d for d in details if not d.get("ok")]
    head = f"Wrong: {len(failed)} of {len(details)} checks failed. Expected "
    each = max(80, (MAX_REASON - len(head)) // max(1, len(failed)) - 2)
    return -1, _cut(head + "; ".join(_cut(_expected(d.get("assertion") or {}), each) for d in failed), MAX_REASON)


def payload(trace):
    reward, reason = verdict(trace)
    return {"task": trace["request"], "trace": condense(trace),
            "outcome": _cut(trace.get("answer") or "(no final answer)", 4000),
            "reward": reward, "reason": reason}


def _trace(session, arm, task, results=None):
    p = os.path.join(results or R.RESULTS, "dolphinbench", session, "traces", arm, "run0", f"{task}.json")
    if not os.path.exists(p):
        return None
    with open(p) as f:
        return json.load(f)


def write_runs(session, arm, out, results=None):
    """runs/<persona>-f<k>.jsonl: the practice runs of each persona's fold k, graded in `session`'s `arm`."""
    f = _load_folds()
    os.makedirs(os.path.join(out, "runs"), exist_ok=True)
    counts = {}
    for p in D.PERSONAS:
        for k in (1, 2):
            rows = []
            for t in sorted(t for t, kk in f.items() if kk == k and t.startswith(p + "-")):
                tr = _trace(session, arm, t, results)
                if tr and tr.get("grade"):
                    rows.append({"practice": t, **payload(tr)})
            with open(os.path.join(out, "runs", f"{p}-f{k}.jsonl"), "w") as fh:
                for r in rows:
                    fh.write(json.dumps(r, ensure_ascii=False) + "\n")
            counts[f"{p}-f{k}"] = {"runs": len(rows), "right": sum(r["reward"] > 0 for r in rows)}
    with open(os.path.join(out, "runs", "source.json"), "w") as fh:
        json.dump({"session": session, "arm": arm, "folds": os.path.relpath(FOLDS, R.ROOT),
                   "folds_sha256": D.sha256(FOLDS), "counts": counts}, fh, indent=1)
    return counts


def _load_folds():
    with open(FOLDS) as f:
        return json.load(f)["folds"]


# --- learning and routing --------------------------------------------------------------------------------------

def _bin():
    b = os.environ.get("MEMSTORE_BIN") or shutil.which("ampup-memory") or shutil.which("memstore")
    if not b:
        raise SystemExit("put the ampup-memory binary on PATH or set MEMSTORE_BIN")
    return b


def _env(**kw):
    # A local store: no catalog, local embeddings; enough daily runs for a whole fold at once.
    env = {k: v for k, v in os.environ.items() if not k.startswith(("MEMSTORE_", "AWS_"))}
    env.update(MEMSTORE_EMBED="local", MEMSTORE_EXTRACT="off", MEMSTORE_RUNS_PER_DAY="100000",
               MEMSTORE_LOG_PER_DAY="100000", **kw)
    # MODEL_URL (and MODEL_KEY): an OpenAI-compatible endpoint for learning and routing, such as
    # evals/claude_shim.py over Claude Code's subscription, in place of OpenRouter.
    if os.environ.get("MODEL_URL"):
        for step in ("MEMSTORE_ADVICE", "MEMSTORE_ADVICE_ROUTE"):
            env[f"{step}_URL"] = os.environ["MODEL_URL"]
            env[f"{step}_KEY"] = os.environ.get("MODEL_KEY", "local")
    return env


def learn(out, model=LEARN_MODEL):
    """Per persona and fold: load the fold's runs into its own store (`runs load`), then learn advice from them
    (`memstore advice`). Prints and keeps what each learned and its tokens."""
    b, done = _bin(), {}
    for p in D.PERSONAS:
        for k in (1, 2):
            name = f"{p}-f{k}"
            runs = os.path.join(out, "runs", f"{name}.jsonl")
            if not os.path.exists(runs) or not os.path.getsize(runs):
                continue   # a fold with no practice runs (the climb's validation and test) learns nothing
            store = os.path.join(out, "stores", name)
            os.makedirs(store, exist_ok=True)
            mark = os.path.join(store, ".loaded")
            if not os.path.exists(mark):
                items = [{k2: v for k2, v in json.loads(l).items() if k2 != "practice"} for l in open(runs)]
                tmp = os.path.join(out, "stores", f"{name}.load.jsonl")
                with open(tmp, "w") as fh:
                    for it in items:
                        fh.write(json.dumps(it, ensure_ascii=False) + "\n")
                r = subprocess.run([b, "runs", "load", "org", tmp, "--local", store], capture_output=True, text=True,
                                   env=_env())
                if r.returncode:
                    raise SystemExit(f"{name}: runs load failed: {(r.stderr or r.stdout)[-600:]}")
                open(mark, "w").write(r.stdout)
            r = subprocess.run([b, "advice", "org", "--local", store], capture_output=True, text=True,
                               env=_env(MEMSTORE_ADVICE="openrouter", MEMSTORE_ADVICE_MODEL=model))
            if r.returncode:
                raise SystemExit(f"{name}: advice failed: {(r.stderr or r.stdout)[-600:]}")
            got = json.loads(r.stdout.strip().splitlines()[-1])
            done[name] = got
            print(name, json.dumps(got)[:400], flush=True)
    with open(os.path.join(out, "learned.json"), "w") as fh:
        json.dump({"model": model, "folds": done}, fh, indent=1)
    return done


class LocalServer:
    """`memstore serve org <port> --local <store>`, with the routing model, for as long as the `with` lasts."""

    def __init__(self, store, log):
        self.store, self.log = store, log

    def __enter__(self):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.proc = subprocess.Popen([_bin(), "serve", "org", str(self.port), "--local", self.store],
                                     stdout=open(self.log, "a"), stderr=subprocess.STDOUT,
                                     # Every learned note is served: memstore's evidence bar (notes ratified by a
                                     # trial arm's judged sessions, MEMSTORE_ADVICE_EVIDENCE, default 3) has no
                                     # sessions to count here; advice-1 predated it.
                                     env=_env(MEMSTORE_ADVICE_ROUTE="openrouter", MEMSTORE_ADVICE_LEARN="off",
                                              MEMSTORE_ADVICE_EVIDENCE="0"))
        self.url = f"http://127.0.0.1:{self.port}"
        for _ in range(240):
            try:
                urllib.request.urlopen(self.url + "/", timeout=2)
                return self
            except urllib.error.HTTPError:
                return self
            except Exception:
                if self.proc.poll() is not None:
                    raise SystemExit(f"serve exited: {self.log}")
                time.sleep(0.5)
        raise SystemExit(f"serve didn't come up: {self.log}")

    def __exit__(self, *a):
        self.proc.terminate()
        self.proc.wait(timeout=30)

    def post(self, path, body):
        req = urllib.request.Request(self.url + path, json.dumps(body).encode(), {"content-type": "application/json"})
        with urllib.request.urlopen(req, timeout=300) as r:
            return json.load(r)


def route(out, tasks=None):
    """served/<task>.md: each test's note, routed by get_advice (POST /advice) in the store learned from the
    other fold's runs. routes.json keeps each test's fold, store, situation and routing time."""
    f = _load_folds()
    tasks = tasks or sorted(f)
    os.makedirs(os.path.join(out, "served"), exist_ok=True)
    idx = os.path.join(out, "routes.json")
    routes = json.load(open(idx)) if os.path.exists(idx) else {}
    for p in D.PERSONAS:
        for k in (1, 2):
            todo = [t for t in tasks if t.startswith(p + "-") and f[t] != k and t not in routes]
            if not todo:
                continue
            name = f"{p}-f{k}"
            with LocalServer(os.path.join(out, "stores", name), os.path.join(out, "stores", f"{name}.serve.log")) as s:
                for t in todo:
                    persona, n = D.parse_task(t)
                    req = _request(persona, n)
                    t0 = time.time()
                    got = s.post("/advice", {"question": req, "max_chars": 7500})
                    text = got.get("text") or got.get("advice") or ""
                    situation = got.get("situation")
                    if text and not text.startswith("Situation:") and situation:
                        text = f"Situation: `{situation}`\n\n{text}"
                    with open(os.path.join(out, "served", f"{t}.md"), "w") as fh:
                        fh.write((text or NO_ADVICE).rstrip() + "\n")
                    routes[t] = {"fold": f[t], "store": name, "situation": situation,
                                 "ms": round(1000 * (time.time() - t0))}
                    with open(idx, "w") as fh:
                        json.dump(routes, fh, indent=0, sort_keys=True)
            print(f"{name}: routed {len(todo)} tests", flush=True)
    return routes


def _request(persona, n):
    """The test's request as the agent is sent it (`[<date>] <request>`), without preparing its apps."""
    with open(os.path.join(D.RELEASE, "tests", persona, f"{int(n):03d}.yaml")) as f:
        t = yaml.safe_load(f)
    return f"[{t['narrative_anchor_date']}] {t['test']}"


def served_sha256(out):
    """The served notes' sha256, as the arm pins them: names and contents, in order."""
    h = hashlib.sha256()
    d = os.path.join(out, "served")
    for name in sorted(os.listdir(d)):
        h.update(name.encode() + b"\0" + hashlib.sha256(open(os.path.join(d, name), "rb").read()).digest())
    return h.hexdigest()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    sp = sub.add_parser("folds")
    sp.add_argument("--check", action="store_true")
    sp = sub.add_parser("runs")
    sp.add_argument("session")
    sp.add_argument("arm")
    sp.add_argument("out")
    sp.add_argument("--results", help="another checkout's results/ (default: this one's)")
    sp = sub.add_parser("learn")
    sp.add_argument("out")
    sp.add_argument("--model", default=LEARN_MODEL)
    sp = sub.add_parser("route")
    sp.add_argument("out")
    sp.add_argument("--split", help="route only this split's tests (default: all 600)")
    sp = sub.add_parser("show")
    sp.add_argument("session")
    sp.add_argument("arm")
    sp.add_argument("task")
    a = ap.parse_args()
    if a.cmd == "folds":
        f = folds()
        bad = check_folds(f)
        if bad:
            raise SystemExit("\n".join(bad[:20]))
        if a.check:
            with open(FOLDS) as fh:
                if json.load(fh)["folds"] != f:
                    raise SystemExit(f"{FOLDS} differs from the rule")
            print("folds match the rule; no fact or message is in both folds of a persona")
            return
        sizes = {p: [sum(1 for t, k in f.items() if t.startswith(p + "-") and k == kk) for kk in (1, 2)]
                 for p in D.PERSONAS}
        with open(FOLDS, "w") as fh:
            json.dump({"rule": "per persona, tests sharing a load-bearing fact or a message one rests on are one "
                               "group; groups are dealt largest first to the smaller fold",
                       "sizes": sizes, "folds": f}, fh, indent=0, sort_keys=True)
            fh.write("\n")
        print(FOLDS, sizes)
    elif a.cmd == "runs":
        print(json.dumps(write_runs(a.session, a.arm, a.out, a.results), indent=1))
    elif a.cmd == "learn":
        learn(a.out, a.model)
    elif a.cmd == "route":
        tasks = None
        if a.split:
            with open(D.split_path(a.split)) as fh:
                tasks = [l.strip() for l in fh if l.strip()]
        route(a.out, tasks)
        print("served sha256", served_sha256(a.out))
    elif a.cmd == "show":
        print(json.dumps(payload(_trace(a.session, a.arm, a.task)), indent=1, ensure_ascii=False))


if __name__ == "__main__":
    main()
