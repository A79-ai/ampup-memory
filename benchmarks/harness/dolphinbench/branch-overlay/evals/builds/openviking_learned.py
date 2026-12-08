"""The `openviking-learned` arms' training set: the practice runs AmpUp's recorder posted, for OpenViking's own trainer.

The user (2026-10-21): the generic-memory column gets "the same train set, grader and outcome" as AmpUp's arms. AmpUp
learned advice from Haiku 5.5's graded practice runs (APPLES.md section 6); OpenViking 0.4.23 has its own training
framework for exactly this (openviking/session/train/), which distils graded rollouts into "experiences" (agent
memories under viking://user/<user>/memories/experiences). evals/builds/openviking_train.py feeds it these records.

Each record is exactly what AmpUp's recorder posted (`POST /runs`) for one practice run, made again by the advice
folder's own `advice_runs.payload` and checked against the sha256 its `runs/fold<k>.jsonl` logged when it was posted
(so the information is identical to what AmpUp saw): the task (the same opening text AmpUp routed on), the condensed
trace, the outcome, and the grader's reward (+1/-1) with its reason. The goal and neutral AmpUp arms recorded the same
runs (`check_same_runs`).

Folds are AmpUp's (one OpenViking user space per fold, so a scored task is only ever served its own fold's
experiences, never what was learned from the runs of its own day or task):
- ORCA-bench: the two day folds of orca-bench/runs/ampup-goal-1/split. Fold k's user (`orca-fold<k>`) is trained on
  runs/fold<k>.jsonl (the days in split/fold<k>_learn.txt) and serves the tasks in split/fold<k>_score.txt.
- SWE-ContextBench: one user (`swe-practice`), the 1,006 historical tasks; no target is a practice task.
- DolphinBench: one user per persona (`dolphin-<persona>`), trained only on that persona's runs of the 180 graded
  practice runs Enterprise Brain's round-4 advice was learned from (results/dolphinbench/climb-r4/advice/runs/
  pooled.jsonl: 60 climb-train tests x 3 runs, each line exactly as memstore loaded it), serving that persona's
  climb-test tests. No practice test is a validation or test test (the climb split keeps tests that share a
  load-bearing fact or a source message in one part).

    python3 -m evals.builds.openviking_learned records orca-bench --out <records.jsonl> --orca-tasks <dir>
    python3 -m evals.builds.openviking_learned records swe-context-bench --out <records.jsonl> --swe-root <dir>
    python3 -m evals.builds.openviking_learned records dolphinbench --out <records.jsonl>
    python3 -m evals.builds.openviking_learned export <bench> --ws <trained workspace>     # to FOLDERS[bench]
    python3 -m evals.builds.openviking_learned render <bench> [--orca-tasks <dir>]          # to SERVED[bench]
    python3 -m evals.builds.openviking_learned leaks orca-bench --orca-tasks <dir>          # SWE: leak_scan.py

The arm serves what was learned the way AmpUp's arms serve their advice (APPLES.md 7, the same delivery): `render`
asks OpenViking's own retrieval (`find` over the task's fold's experiences, as that user) with the opening text AmpUp
routed the task on, keeps the top experiences by OpenViking's score, whole, up to the median length of the row's
ampup-goal served advice, and writes one file per task, which the arm's `get_advice` prints once, first. The folder is
leak-scanned and pinned like AmpUp's served folders; the arm's search is exactly the `openviking` arm's.
"""
import argparse
import hashlib
import importlib.util
import json
import os
import re
import sys

from evals import results as R

ORCA_ADVICE = "orca-bench/runs/ampup-goal-1"          # the goal arm's folder (advice_runs.py, split/, runs/)
ORCA_NOGOAL = "orca-bench/runs/ampup-nogoal-1"
SWE_ADVICE = "evals/advice/swe-context-bench/goal-1"
SWE_NOGOAL = "evals/advice/swe-context-bench/nogoal-1"
SWE_SESSION = "2026-10-20-practice-haiku-2"           # results/swe-context-practice/<session>: the practice runs
DOLPHIN_RUNS = "results/dolphinbench/climb-r4/advice/runs/pooled.jsonl"   # what round 4's advice was learned from
# The notes Enterprise Brain served on the 480 test tests (main-test-480's climb-r4-notes-test-main arm): each trace's
# prefetched.note. Their median length is the most experience text one test is served.
DOLPHIN_SERVED_TRACES = "results/dolphinbench/main-test-480/traces/climb-r4-notes-test-main/run0"
DOLPHIN_TEST_SPLIT = "evals/splits/dolphinbench/climb-test.txt"
EXPERIENCES = "viking://user/{user}/memories/experiences"

# What the benchmark's grader checks, said once for every case: no task's own answer is in a rubric.
RUBRICS = {
    "orca-bench": {
        "name": "orca_incident_report",
        "description": ("The benchmark's grader reads the incident report the agent wrote to /app/report.md and "
                        "compares it with the incident's true root causes."),
        "criterion": ("root_causes_named",
                      "When an incident began in the reported window, the report names every root cause (each "
                      "feature-flag change behind the incident, with when it changed); when none began, the report "
                      "claims no incident. Graded right (+1) or wrong (-1)."),
    },
    "swe-context-bench": {
        "name": "swe_bench_resolved",
        "description": ("The benchmark's grader, the official SWE-bench harness, applies the agent's final patch in "
                        "the task's image and runs the tests the issue's fix must make pass and the tests that "
                        "passed before."),
        "criterion": ("resolved",
                      "The issue's failing tests now pass and no previously passing test fails. Graded resolved "
                      "(+1) or unresolved (-1)."),
    },
    "crmarena-pro": {
        "name": "crmarena_answer_correct",
        "description": ("The benchmark's grader compares the agent's final answer to a business question about the "
                        "Salesforce organization with the expected answer."),
        "criterion": ("answer_matches",
                      "The final answer's token F1 against the expected answer is at least 0.5. Graded right (+1) "
                      "or wrong (-1)."),
    },
    "dolphinbench": {
        "name": "dolphinbench_request_done",
        "description": ("The benchmark's grader checks what the assistant did for the person (the emails, messages, "
                        "calendar events and CRM changes its tools made) against the request's checks, with a model "
                        "judge for the checks that need one."),
        "criterion": ("all_checks_pass",
                      "Every check on the resulting actions passes. Graded passed (+1) or failed (-1)."),
    },
    "alfworld": {
        "name": "alfworld_goal_met",
        "description": ("The benchmark's grader is the ALFWorld text environment itself: after a clean reset, the agent "
                        "has at most 50 decisions (one action each) to reach the game's goal state."),
        "criterion": ("goal_met",
                      "The environment's own won flag is set within the 50 decisions. Graded won (+1) or lost (-1)."),
    },
}


def _module(path, name):
    spec = importlib.util.spec_from_file_location(name, os.path.join(R.ROOT, path))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def _jsonl(path):
    with open(os.path.join(R.ROOT, path)) as f:
        return [json.loads(l) for l in f if l.strip()]


def digest(run, rw):
    """The sha256 advice_runs.py logged for a posted run: json.dumps([run, reward], sort_keys=True)."""
    return hashlib.sha256(json.dumps([run, rw], sort_keys=True).encode()).hexdigest()


def check_same_runs(a, b):
    """The goal and neutral AmpUp arms recorded the same practice runs: the same tasks, the same posted bytes."""
    for name in sorted(os.listdir(os.path.join(R.ROOT, a, "runs"))):
        x = [(r["task"], r["sha256"]) for r in _jsonl(f"{a}/runs/{name}")]
        y = [(r["task"], r["sha256"]) for r in _jsonl(f"{b}/runs/{name}")]
        if x != y:
            raise SystemExit(f"{a} and {b} recorded different runs in {name}")
    return True


def user(bench, fold):
    """The OpenViking user a fold's runs train (and whose experiences its tasks are served); DolphinBench's fold is
    the persona."""
    return {"orca-bench": f"orca-fold{fold}", "swe-context-bench": "swe-practice",
            "dolphinbench": f"dolphin-{fold}"}[bench]


def orca_folds():
    """fold -> {"learn": task ids whose runs it trains on, "score": the tasks it serves}, from AmpUp's split."""
    d = os.path.join(R.ROOT, ORCA_ADVICE, "split")
    read = lambda n: [l.strip() for l in open(os.path.join(d, n)) if l.strip()]   # noqa: E731
    return {k: {"learn": read(f"fold{k}_learn.txt"), "score": read(f"fold{k}_score.txt")} for k in (1, 2)}


def scopes(bench):
    """task -> the OpenViking user its search reads (its fold's), for every task the arm may score."""
    if bench == "orca-bench":
        out = {}
        for k, f in orca_folds().items():
            for t in f["score"]:
                if t in out:
                    raise SystemExit(f"{t} is scored by two folds")
                out[t] = user(bench, k)
        return out
    if bench == "dolphinbench":
        return {t: user(bench, t.rsplit("-", 1)[0]) for t in _lines(DOLPHIN_TEST_SPLIT)}
    return None   # SWE: one user for every target (no target is a practice task)


def _lines(path):
    with open(os.path.join(R.ROOT, path)) as f:
        return [l.strip() for l in f if l.strip()]


def orca_records(tasks_dir):
    m = _module(f"{ORCA_ADVICE}/advice_runs.py", "orca_advice_runs")
    check_same_runs(ORCA_ADVICE, ORCA_NOGOAL)
    folds, trials, out = orca_folds(), m._trials(), []
    for k in (1, 2):
        logged = _jsonl(f"{ORCA_ADVICE}/runs/fold{k}.jsonl")
        if [r["task"] for r in logged] != folds[k]["learn"]:
            raise SystemExit(f"fold {k}: the posted runs aren't the fold's learning set")
        for r in logged:
            run, rw = m.payload(tasks_dir, r["task"], trials[r["task"]])
            if digest(run, rw) != r["sha256"]:
                raise SystemExit(f"{r['task']}: not the run AmpUp's recorder posted (sha256 differs)")
            out.append({"id": r["task"], "fold": k, "user": user("orca-bench", k), **run, **rw, "sha256": r["sha256"]})
    return out


def swe_records(root):
    """`root` holds results/swe-context-practice/<session>/{none.jsonl,traces/none/run0/<task>/...} as the session's
    packed traces restore them (trajectory.jsonl, final.txt, patch.diff, grader.json)."""
    m = _module("evals/advice/swe-context-bench/advice_runs.py", "swe_advice_runs")
    check_same_runs(SWE_ADVICE, SWE_NOGOAL)
    m.ROOT = os.path.abspath(root)
    history = {r["instance_id"]: r for r in m._jsonl(m.HISTORY)}
    targets = {r["instance_id"] for r in m._jsonl(m.TARGETS)}
    got = m.graded(SWE_SESSION)
    rec, out = m.Practice(got), []
    for r in _jsonl(f"{SWE_ADVICE}/runs/fold1.jsonl"):
        if r["task"] in targets:
            raise SystemExit(f"{r['task']} is a target: practice runs are historical tasks only")
        run, rw = m.payload(r["task"], history, rec, *got[r["task"]])
        if digest(run, rw) != r["sha256"]:
            raise SystemExit(f"{r['task']}: not the run AmpUp's recorder posted (sha256 differs)")
        out.append({"id": r["task"], "fold": 1, "user": user("swe-context-bench", 1), **run, **rw, "sha256": r["sha256"]})
    return out


def dolphin_records():
    """Round 4's 180 practice runs, one record each, in pooled.jsonl's order: the line's own task (the dated request
    the agent was sent), condensed trace, outcome, reward (+1/-1) and reason, as memstore loaded them. Each practice
    test ran 3 times, so a record's id is `<test>-run<k>`; its sha256 is of the pooled line, json.dumps(sort_keys)."""
    climb = {}
    for part in ("train", "val", "test"):
        for t in _lines(f"evals/splits/dolphinbench/climb-{part}.txt"):
            climb[t] = part
    out, seen = [], {}
    for line in _jsonl(DOLPHIN_RUNS):
        t = line["practice"]
        if climb.get(t) != "train":
            raise SystemExit(f"{t} is a practice run outside climb-train ({climb.get(t)})")
        seen[t] = seen.get(t, 0) + 1
        persona = t.rsplit("-", 1)[0]
        out.append({"id": f"{t}-run{seen[t]}", "practice": t, "fold": persona, "user": user("dolphinbench", persona),
                    "task": line["task"], "trace": line["trace"], "outcome": line["outcome"],
                    "reward": line["reward"], "reason": line["reason"],
                    "sha256": hashlib.sha256(json.dumps(line, sort_keys=True).encode()).hexdigest()})
    return out


# --- the learned experiences, the served advice and its leak scan

FOLDERS = {"orca-bench": "orca-bench/runs/openviking-learned/experiences",
           "swe-context-bench": "evals/advice/swe-context-bench/openviking-learned/experiences",
           "dolphinbench": "results/dolphinbench/openviking-learned/experiences"}
# One file per task, <task>.md, printed by the arm's get_advice (the AmpUp arms' command and section), and routes.json
SERVED = {"orca-bench": "orca-bench/runs/openviking-learned/served",
          "swe-context-bench": "evals/advice/swe-context-bench/openviking-learned/served",
          "dolphinbench": "results/dolphinbench/openviking-learned/served"}
# SWE-ContextBench Full's targets outside Lite (render --full); the arm's full folder is Lite's 99 files, byte for byte,
# plus these (evals/advice/swe-context-bench/full/README.md)
SERVED_FULL = "evals/advice/swe-context-bench/full/openviking-learned/served-rendered"
# The row's ampup-goal served advice: its median length is the most experience text one task is served
AMPUP_SERVED = {"orca-bench": "orca-bench/runs/ampup-goal-1/served-repaired",
                "swe-context-bench": "evals/advice/swe-context-bench/goal-1/served-repaired"}
NO_ADVICE = "No advice for this kind of question."   # what get_advice prints when nothing is served (AmpUp's words)
POOL = 50                                            # experiences asked of `find` per task, ranked by its score
# upstream SWEContextBench's reference cases (git-ignored vendor checkout), read by the leak scan alone
SWE_CASES = os.path.join(R.ROOT, "swe-context-bench", "vendor", "SWEContextBench", "cases", "SWEContextBench Full")


def strip_fields(text):
    """An experience's text without OpenViking's trailing <!-- MEMORY_FIELDS ... --> block."""
    i = text.find("<!-- MEMORY_FIELDS")
    return (text[:i] if i >= 0 else text).rstrip() + "\n"


def export(bench, ws):
    """Copy each user's experiences out of a trained workspace (<ws>/viking/default/user/<user>/memories/experiences)
    into the repo without OpenViking's metadata block; returns {user: count}."""
    out, dest = {}, os.path.join(R.ROOT, FOLDERS[bench])
    folds = {"orca-bench": (1, 2), "dolphinbench": ("alex", "morgan", "riley")}.get(bench, (1,))
    users = sorted({user(bench, k) for k in folds})
    for u in users:
        src = os.path.join(ws, "viking", "default", "user", u, "memories", "experiences")
        d = os.path.join(dest, u)
        os.makedirs(d, exist_ok=True)
        names = sorted(n for n in os.listdir(src) if n.endswith(".md") and not n.startswith(".")) \
            if os.path.isdir(src) else []
        for n in names:
            with open(os.path.join(src, n)) as f, open(os.path.join(d, n), "w") as g:
                g.write(strip_fields(f.read()))
        out[u] = len(names)
    return out


def experiences(bench):
    """{user: {name: text}} of the exported experiences."""
    base = os.path.join(R.ROOT, FOLDERS[bench])
    out = {}
    for u in sorted(os.listdir(base)) if os.path.isdir(base) else []:
        if os.path.isdir(os.path.join(base, u)):
            out[u] = {n: open(os.path.join(base, u, n)).read()
                      for n in sorted(os.listdir(os.path.join(base, u))) if n.endswith(".md")}
    return out


def budget(bench):
    """The median character length of the row's ampup-goal served advice (every file of its pinned folder); for
    DolphinBench, of the notes Enterprise Brain served on the 480 test tests (each main-test-480 trace's
    prefetched.note; the 9 tests it served none are left out)."""
    import statistics
    if bench == "dolphinbench":
        d = os.path.join(R.ROOT, DOLPHIN_SERVED_TRACES)
        notes = [(json.load(open(os.path.join(d, n))).get("prefetched") or {}).get("note")
                 for n in sorted(os.listdir(d)) if n.endswith(".json")]
        return int(statistics.median(len(x) for x in notes if x))
    d = os.path.join(R.ROOT, AMPUP_SERVED[bench])
    return int(statistics.median(len(open(os.path.join(d, n)).read()) for n in os.listdir(d) if n.endswith(".md")))


def budget_from(bench):
    if bench == "dolphinbench":
        return f"the median length of the notes served in {DOLPHIN_SERVED_TRACES}/*.json (prefetched.note)"
    return f"the median length of {AMPUP_SERVED[bench]}/*.md"


def targets(bench, orca_tasks=None, full=False):
    """task -> (the OpenViking user that serves it, the opening text AmpUp routed it on), for every task AmpUp's
    served folder holds: ORCA, each fold's scored tasks with its fold's user; SWE, the Lite targets, or with `full`
    SWE-ContextBench Full's targets outside Lite, with Full's text (the AmpUp arms' full/route_full.py routes the same
    targets on the same text)."""
    if bench == "orca-bench":
        m = _module(f"{ORCA_ADVICE}/advice_runs.py", "orca_advice_runs")
        return {t: (u, m.question(orca_tasks, t)) for t, u in sorted(scopes(bench).items())}
    if bench == "dolphinbench":   # the dated request, as the agent is sent it and as Enterprise Brain routed it
        from evals.adapters.dolphinbench import advice as dolphin_advice
        return {t: (u, dolphin_advice._request(*t.rsplit("-", 1))) for t, u in sorted(scopes(bench).items())}
    m = _module("evals/advice/swe-context-bench/advice_runs.py", "swe_advice_runs")
    history = {r["instance_id"] for r in m._jsonl(m.HISTORY)}
    lite = {r["instance_id"] for r in m._jsonl(m.LITE)}
    rows = [r for r in m._jsonl(m.TARGETS) if r["instance_id"] not in lite] if full else m._jsonl(m.LITE)
    out = {}
    for r in sorted(rows, key=lambda r: r["instance_id"]) if full else rows:
        if r["instance_id"] in history:
            raise SystemExit(f"{r['instance_id']} is a practice task")
        out[r["instance_id"]] = (user(bench, 1), m.question(r))
    return out


def ranked(find, user_, query, names):
    """OpenViking's own retrieval over one user's experiences: [(name, score)] by its score, best first."""
    root = EXPERIENCES.format(user=user_) + "/"
    got = []
    for h in find(user_, query, root.rstrip("/"), min(POOL, len(names))):
        uri = str(h.get("uri", ""))
        name = uri[len(root):] if uri.startswith(root) else ""
        if name in names and name not in {n for n, _ in got}:
            got.append((name, float(h.get("score") or 0)))
    return sorted(got, key=lambda x: -x[1])


def compose(hits, texts, limit):
    """The served file: the top experiences by score, each whole, while the file stays within `limit` characters."""
    blocks, kept = [], []
    for name, score in hits:
        block = f"# Experience: {name[:-3]}\n\n{texts[name].strip()}\n"
        if len("\n".join(blocks + [block])) > limit:
            break
        blocks.append(block)
        kept.append([name, round(score, 4), len(block)])
    return ("\n".join(blocks) if blocks else NO_ADVICE + "\n"), kept


def render(bench, find, orca_tasks=None, full=False):
    """Write SERVED[bench]/<task>.md for every target and routes.json (what each task was served, and why); with
    `full` (SWE), SERVED_FULL's for Full's targets outside Lite, with the same experiences, retrieval and budget."""
    exp, limit = experiences(bench), budget(bench)
    out = os.path.join(R.ROOT, SERVED_FULL if full else SERVED[bench])
    os.makedirs(out, exist_ok=True)
    routes = {}
    for t, (u, q) in targets(bench, orca_tasks, full).items():
        hits = ranked(find, u, q, exp[u])
        text, kept = compose(hits, exp[u], limit)
        with open(os.path.join(out, f"{t}.md"), "w") as f:
            f.write(text)
        routes[t] = {"user": u, "query_sha256": hashlib.sha256(q.encode()).hexdigest(), "candidates": len(hits),
                     "kept": kept, "chars": len(text)}
    n = [len(r["kept"]) for r in routes.values()]
    summary = {"budget": limit, "budget_from": budget_from(bench),
               "pool": POOL, "tasks": len(routes), "experiences_served": {"min": min(n), "max": max(n),
                                                                         "mean": round(sum(n) / len(n), 2)},
               "no_advice": sum(1 for x in n if not x)}
    with open(os.path.join(os.path.dirname(out), "routes.json"), "w") as f:
        json.dump({**summary, "tasks_served": routes}, f, indent=1, sort_keys=True)
        f.write("\n")
    return summary


def openviking_find(url):
    """`find` on a running openviking-server as one user (auth mode dev: the account and user are headers)."""
    import urllib.request

    def find(user_, query, target, limit):
        req = urllib.request.Request(url + "/api/v1/search/find", method="POST",
                                     data=json.dumps({"query": query, "target_uri": target, "limit": limit}).encode(),
                                     headers={"Content-Type": "application/json", "X-OpenViking-Account": "default",
                                              "X-OpenViking-User": user_})
        with urllib.request.urlopen(req, timeout=120) as r:
            res = json.load(r).get("result") or {}
        return (res.get("memories") or []) + (res.get("resources") or [])
    return find


def served_leaks(bench, orca_tasks):
    """ORCA's scan of a served folder, as AmpUp's was (orca-bench/runs/ampup-goal-1/README.md): no task's id or
    root-cause event time (HH:MM UTC, HH:MM:SS, ISO) in its own served file. SWE's served folder is scanned with
    AmpUp's own tool, evals/advice/swe-context-bench/leak_scan.py."""
    d = os.path.join(R.ROOT, SERVED[bench])
    hits, checked = {}, 0
    for n in sorted(os.listdir(d)):
        t = n[:-3]
        needles = [t] + orca_answers(orca_tasks, t)
        checked += len(needles)
        got = scan({n: open(os.path.join(d, n)).read()}, needles)
        if got:
            hits[t] = sorted(got)
    return {"files": len(os.listdir(d)), "needles_checked": checked, "with_hits": len(hits), "hits": hits,
            "rule": "the task's id or a root-cause event time (HH:MM UTC, HH:MM:SS, ISO) in its own served file"}


def _hhmm_forms(iso):
    import datetime
    t = datetime.datetime.fromisoformat(iso.replace("Z", "+00:00")).astimezone(datetime.timezone.utc)
    return [t.strftime("%H:%M UTC"), t.strftime("%H:%M:%S"), t.strftime("%Y-%m-%dT%H:%M")]


def orca_answers(tasks_dir, task):
    """A scored ORCA task's own answer: its root-cause event times (HH:MM UTC, HH:MM:SS and ISO forms), as AmpUp's
    served-advice scan checked them."""
    import tomllib
    meta = tomllib.load(open(os.path.join(tasks_dir, task, "task.toml"), "rb"))["metadata"]
    return sorted({f for e in meta.get("events") or [] for f in _hhmm_forms(e["event_time"])})


def scan(texts, needles):
    """{needle: [names of the texts holding it]} for the needles found."""
    hits = {}
    for n in needles:
        if not n:
            continue
        found = [name for name, t in texts.items() if n in t]
        if found:
            hits[n] = found
    return hits


def main(argv=None):
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("records")
    r.add_argument("bench", choices=sorted(RUBRICS))
    r.add_argument("--out", required=True)
    r.add_argument("--orca-tasks", help="ORCA-bench's tasks folder (each task's instruction.md and task.toml)")
    r.add_argument("--swe-root", help="where the practice session's traces are restored (see swe_records)")
    e = sub.add_parser("export")
    e.add_argument("bench", choices=sorted(RUBRICS))
    e.add_argument("--ws", required=True, help="the trained workspace (<out>/ws)")
    v = sub.add_parser("render")
    v.add_argument("bench", choices=sorted(RUBRICS))
    v.add_argument("--orca-tasks", help="ORCA-bench's tasks folder (each task's instruction.md)")
    v.add_argument("--port", type=int, default=9660)
    v.add_argument("--key-file", help="the OpenRouter key for the query embeddings (else OPENROUTER_API_KEY)")
    v.add_argument("--embed-via", help="an OpenAI-compatible pass-through to OpenRouter for them (a meter)")
    v.add_argument("--full", action="store_true", help="SWE: Full's targets outside Lite, to SERVED_FULL")
    k = sub.add_parser("leaks")
    k.add_argument("bench", choices=["orca-bench"])
    k.add_argument("--orca-tasks", required=True, help="ORCA-bench's tasks folder (each task's task.toml)")
    a = ap.parse_args(argv)
    if a.cmd == "export":
        print(json.dumps(export(a.bench, a.ws)))
        return 0
    if a.cmd == "render":   # the pinned trained build, restored (python -m evals build <bench>/openviking-learned)
        from evals import builds, workspaces
        from evals.builds import openviking
        if a.bench == "orca-bench" and not a.orca_tasks:
            ap.error("--orca-tasks is required")
        s = builds.spec(f"{a.bench}/openviking-learned")
        m = builds.built(s)
        if not m:
            raise SystemExit(f"{s['ref']} isn't restored here: python -m evals build {s['ref']}")
        key = open(a.key_file).read().strip() if a.key_file else None
        srv = openviking.Server(s, openviking.workspace(m, os.path.join(workspaces.WORK, "recorded")), a.port,
                                api_key=key, embed_via=a.embed_via)
        try:
            print(json.dumps(render(a.bench, openviking_find(srv.url), a.orca_tasks, a.full)))
        finally:
            srv.close()
        return 0
    if a.cmd == "leaks":
        rep = served_leaks(a.bench, a.orca_tasks)
        with open(os.path.join(os.path.dirname(os.path.join(R.ROOT, SERVED[a.bench])), "leak-scan.json"), "w") as f:
            json.dump(rep, f, indent=1)
            f.write("\n")
        print(json.dumps({k: v for k, v in rep.items() if k != "hits"}))
        return 1 if rep["with_hits"] else 0
    if a.cmd == "records":
        if a.bench == "orca-bench":
            if not a.orca_tasks:
                ap.error("--orca-tasks is required")
            recs = orca_records(a.orca_tasks)
        elif a.bench == "dolphinbench":
            recs = dolphin_records()
        else:
            if not a.swe_root:
                ap.error("--swe-root is required")
            recs = swe_records(a.swe_root)
        with open(a.out, "w") as f:
            for x in recs:
                f.write(json.dumps(x) + "\n")
        by = {}
        for x in recs:
            by.setdefault(x["user"], [0, 0])[x["reward"] > 0] += 1
        print(json.dumps({"records": len(recs), "by_user": {u: {"wrong": w, "right": rt} for u, (w, rt) in by.items()}}))


if __name__ == "__main__":
    sys.exit(main())
