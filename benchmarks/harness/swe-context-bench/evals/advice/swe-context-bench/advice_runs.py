#!/usr/bin/env python3
"""memstore's advice on SWE-ContextBench: record the graded historical attempts, then route each target to its note.

One module for both AmpUp arms: each arm's folder (goal-1 for the swe-context goal, nogoal-1 for the neutral goal)
has an advice_runs.py that calls main() with its own folder, where runs/, served/, notes/ and routes go.

The practice runs are Claude Haiku 5.5's own, without AmpUp memory (the evaluation protocol): arm `none` of a swe-context-practice
session, one run on each of the 1,006 historical tasks in the scored SWE harness, graded by the official SWE-bench
harness (evals/adapters/swe_history.py). None is a target. (`--bench swe-context-history` reads the recorded GPT-6
Luna attempts, graded, instead: a reference only.) For each graded run (a row whose `resolved` is 0 or 1; an
infrastructure failure is left out), `record` keeps:
- the task: the issue as the agent read it (`Repository: <repo>\\nIssue:\\n<problem statement>`), which is also the
  question each target is routed with;
- a condensed trace: the agent's messages, its commands with their exit codes, and the files it changed, in order;
  a long run keeps its end (memstore keeps 20,000 characters);
- the outcome: the final patch's files and line counts, and the agent's final summary;
- the reward, +1 if resolved, else -1, with a reason from the grader's report: the issue's tests still failing, the
  previously passing tests it broke, or that the patch was empty, didn't apply, or its tests ran out of time. It
  never holds the reference patch or the test patch.

`route` asks memstore's get_advice (POST /advice) for each of SWE-ContextBench Lite's 99 targets (only the Lite mini
is run) with the same question, and writes the answer to served/<task>.md as the MCP tool prints it.

    python3 <arm dir>/advice_runs.py record 1 --session <swe-context-history session> --url <memstore>
    python3 <arm dir>/advice_runs.py route 1 --url <memstore>
    python3 <arm dir>/advice_runs.py export 1 --url <memstore>
    python3 <arm dir>/advice_runs.py show <task> --session <session>      # what `record` would send, no server
"""
import argparse
import hashlib
import json
import os
import re
import sys
import tarfile
import time
import urllib.error
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", ".."))
RECORDED = os.path.join(ROOT, "results", "swe-context-history", "full-v5")
HISTORY = os.path.join(ROOT, "swe-context-bench", "data", "full", "history_tasks.jsonl")
TARGETS = os.path.join(ROOT, "swe-context-bench", "data", "full", "tasks.jsonl")   # Full's 357: never a practice run
LITE = os.path.join(ROOT, "swe-context-bench", "data", "tasks.jsonl")                # Lite's 99: the ones routed
NO_ADVICE = "No advice for this kind of question."

MAX_TRACE = 20_000     # memstore's limit on a run's trace
MAX_REASON = 500       # and on a reward's reason
MAX_OUTCOME = 4_000
MESSAGE = 300          # characters of each agent message kept
COMMAND = 200          # of each command
SUMMARY = 2_500        # of the final summary
NAMES = 3              # test names named in a reason, per kind


def _one_line(s):
    return re.sub(r"\s+", " ", s or "").strip()


def _cut(s, n):
    return s if len(s) <= n else s[: n - 1] + "…"


MAX_QUESTION = 4_000   # memstore's limit on a run's task and on an advice question


def question(row):
    """The issue as the agent read it (evals/adapters/swe_context.py PROMPT), without the instructions every task has;
    a long issue keeps its first 4,000 characters (memstore's limit on a task and a question)."""
    return _cut(f"Repository: {row['repo']}\nIssue:\n{row['problem_statement'].strip()}", MAX_QUESTION)


def _jsonl(path):
    return [json.loads(l) for l in open(path) if l.strip()]


def condense(events):
    """The agent's messages, its commands and exit codes, and the files it changed, in order. A long run keeps its
    end: the advisor reads how it finished."""
    out = []
    for e in events:
        if e.get("type") != "item.completed":
            continue
        it = e.get("item") or {}
        kind = it.get("type")
        if kind == "agent_message":
            out.append(f"[agent] {_cut(_one_line(it.get('text')), MESSAGE)}")
        elif kind == "command_execution":
            cmd = re.sub(r"^/bin/bash -lc ", "", _one_line(it.get("command")))
            out.append(f"$ {_cut(cmd, COMMAND)}  -> exit {it.get('exit_code')}")
        elif kind == "file_change":
            files = ", ".join(f"{c.get('kind')} {str(c.get('path', '')).removeprefix('/testbed/')}"
                              for c in it.get("changes") or [])
            out.append(f"[edit] {_cut(files, COMMAND)}")
        elif kind == "mcp_tool_call":
            out.append(f"[tool] {it.get('server')}.{it.get('tool')}")
    text = "\n".join(out)
    while len(text) > MAX_TRACE and len(out) > 1:
        out = out[max(1, len(out) // 20):]
        text = "(earlier steps left out)\n" + "\n".join(out)
    return text[-MAX_TRACE:] or "(no steps)"


def diffstat(patch):
    """The patch's files with lines added and removed, as `git diff --stat` counts them."""
    files, cur = [], None
    for line in patch.splitlines():
        m = re.match(r"^diff --git a/(\S+) b/(\S+)", line)
        if m:
            cur = [m.group(2), 0, 0]
            files.append(cur)
        elif cur and line.startswith("+") and not line.startswith("+++"):
            cur[1] += 1
        elif cur and line.startswith("-") and not line.startswith("---"):
            cur[2] += 1
    return files


def outcome(patch, final):
    files = diffstat(patch)
    head = ("The final patch changed nothing." if not files else
            "The final patch: " + "; ".join(f"{f} (+{a} -{d})" for f, a, d in files[:20])
            + (f"; and {len(files) - 20} more files" if len(files) > 20 else "") + ".")
    said = _cut((final or "").strip(), SUMMARY) or "(no final summary)"
    return _cut(f"{head}\nThe agent's final summary (unverified when it was written):\n{said}", MAX_OUTCOME)


def _names(xs):
    xs = list(xs or [])
    return ", ".join(_cut(x, 120) for x in xs[:NAMES]) + (f" and {len(xs) - NAMES} more" if len(xs) > NAMES else "")


def verdict(grade, timed_out):
    """(reward, reason) from the grader's report: what still failed, never what the fix should have been."""
    late = " The agent ran out of its 900 seconds." if timed_out else ""
    if grade.get("resolved"):
        return 1, _cut("Resolved: the issue's failing tests now pass and no previously passing test broke." + late,
                       MAX_REASON)
    err = grade.get("error")
    if err == "No patch":
        return -1, _cut("Unresolved: the attempt left no change in the repository (an empty patch)." + late, MAX_REASON)
    if err == "Patch failed":
        return -1, _cut("Unresolved: the attempt's patch did not apply to the repository." + late, MAX_REASON)
    if err == "Tests timed out":
        return -1, _cut("Unresolved: with the patch, the tests ran past the grader's time limit." + late, MAX_REASON)
    st = grade.get("tests_status") or {}
    f2p, p2p = st.get("FAIL_TO_PASS") or {}, st.get("PASS_TO_PASS") or {}
    parts = []
    if f2p.get("failure"):
        n = len(f2p.get("failure") or []) + len(f2p.get("success") or [])
        parts.append(f"{len(f2p['failure'])} of the {n} tests the issue's fix must make pass still fail "
                     f"({_names(f2p['failure'])})")
    if p2p.get("failure"):
        parts.append(f"{len(p2p['failure'])} previously passing tests now fail ({_names(p2p['failure'])})")
    said = "; ".join(parts) or ("with the patch the grader's tests gave no results (it may break the build, or clash "
                                "with the tests the issue adds)")
    return -1, _cut(f"Unresolved: {said}." + late, MAX_REASON)


class Recorded:
    """The recorded attempts' files, read straight from the packed traces (checked against the recorded sha256)."""

    WANT = ("trajectory.jsonl", "final.txt")

    def __init__(self):
        index = json.load(open(os.path.join(RECORDED, "traces.archive.json")))
        tar = os.path.join(RECORDED, index["archive"])
        h = hashlib.sha256()
        with open(tar, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        if h.hexdigest() != index["archive_sha256"]:
            raise SystemExit(f"{tar} isn't the archive traces.archive.json records")
        self.files = {}
        with tarfile.open(tar) as t:
            for m in t:
                p = m.name.split("/")
                if len(p) == 5 and p[:3] == ["traces", "none", "run0"] and p[4] in self.WANT:
                    self.files[(p[3], p[4])] = t.extractfile(m).read().decode("utf-8", "replace")

    def events(self, task):
        return [json.loads(l) for l in self.files.get((task, "trajectory.jsonl"), "").splitlines() if l.strip()]

    def final(self, task):
        return self.files.get((task, "final.txt"), "")


class Practice:
    """Haiku's practice runs' files, in the swe-context-practice session itself, beside each row's trace."""

    def __init__(self, rows):
        self.dirs = {t: os.path.dirname(os.path.join(ROOT, r["trace"])) for t, (r, _) in rows.items()}

    def _read(self, task, name):
        p = os.path.join(self.dirs[task], name)
        return open(p, errors="replace").read() if os.path.exists(p) else ""

    def events(self, task):
        return [json.loads(l) for l in self._read(task, "trajectory.jsonl").splitlines() if l.strip()]

    def final(self, task):
        return self._read(task, "final.txt")


# The sessions practice runs come from: Haiku's own (the advice's, the evaluation protocol), or the recorded Luna attempts graded
# (a reference only): benchmark -> (arm, where each attempt's files are)
SOURCES = {"swe-context-practice": ("none", Practice), "swe-context-history": ("recorded", lambda rows: Recorded())}


def graded(session, bench="swe-context-practice"):
    """task -> (row, grade) for the session's graded attempts; infrastructure failures (no `resolved`) left out."""
    sdir = os.path.join(ROOT, "results", bench, session)
    out = {}
    for r in _jsonl(os.path.join(sdir, SOURCES[bench][0] + ".jsonl")):
        if r["metrics"].get("resolved") is None:
            continue
        g = json.load(open(os.path.join(ROOT, r["grader"]["report"])))
        out[r["task"]] = (r, g)
    return out


def payload(task, history, rec, row, grade):
    patch = open(os.path.join(ROOT, os.path.dirname(row["grader"]["report"]), "patch.diff")).read()
    reward, reason = verdict(grade, (row.get("setup") or {}).get("timed_out"))
    run = {"task": question(history[task]), "trace": condense(rec.events(task)),
           "outcome": outcome(patch, rec.final(task))}
    return run, {"reward": reward, "reason": reason}


def _post(url, path, body, timeout=600):
    req = urllib.request.Request(url.rstrip("/") + path, data=json.dumps(body).encode(), method="POST",
                                 headers={"content-type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        e.msg = f"{e.msg}: {e.read()[:500].decode(errors='replace')}"   # memstore says why
        raise


def _tool(url, name, args):
    got = _post(url, "/mcp", {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": {"name": name, "arguments": args}})
    if "error" in got:
        raise SystemExit(f"{name}: {got['error']}")
    return "".join(c.get("text", "") for c in got["result"].get("content") or [])


BATCH = 20    # runs a request: memstore takes up to 1,000, but closes a body of 500 traces (about 10 MB) unread


def _record_batch(url, runs):
    """Run ids for `runs` recorded in one request with their rewards (memstore's batch POST /runs), or [] when this memstore
    records one run at a time (it reads the batch as one run without a task: a 400)."""
    try:
        return _post(url, "/runs", {"runs": runs})["run_ids"]
    except urllib.error.HTTPError as e:
        if e.code == 400:
            print("this memstore records one run at a time", file=sys.stderr)
            return []
        raise


def record(a, here):
    if not a.session:
        raise SystemExit("record needs --session: the swe-context-practice session of graded practice runs")
    targets = {r["instance_id"] for r in _jsonl(TARGETS)}
    history = {r["instance_id"]: r for r in _jsonl(HISTORY)}
    got = graded(a.session, a.bench)
    bad = sorted(set(got) & targets)
    if bad or not set(got) <= set(history):
        raise SystemExit(f"practice runs must be historical tasks, never targets: {bad[:5]}")
    os.makedirs(os.path.join(here, "runs"), exist_ok=True)
    log = os.path.join(here, "runs", f"fold{a.fold}.jsonl")
    done = {json.loads(l)["task"] for l in open(log)} if os.path.exists(log) else set()
    todo = sorted(t for t in got if t not in done)
    print(f"fold {a.fold}: {len(done)} recorded, {len(todo)} to record "
          f"({sum(got[t][0]['metrics']['resolved'] == 1 for t in todo)} resolved)", file=sys.stderr)
    rec = SOURCES[a.bench][1](got)
    items = [(t, *payload(t, history, rec, *got[t])) for t in todo]
    one = None
    with open(log, "a") as f:
        for i in range(0, len(items), BATCH):
            chunk = items[i:i + BATCH]
            ids = _record_batch(a.url, [{**run, **rw} for _, run, rw in chunk]) if i == 0 or one is False else []
            one = not ids
            if one:   # a memstore before #215 (bulk runs): one run and its reward at a time
                ids = []
                for _, run, rw in chunk:
                    ids.append(_post(a.url, "/runs", run)["run_id"])
                    _post(a.url, "/runs/reward", {"run_id": ids[-1], **rw})
            for rid, (t, run, rw) in zip(ids, chunk):
                digest = hashlib.sha256(json.dumps([run, rw], sort_keys=True).encode()).hexdigest()
                f.write(json.dumps({"task": t, "run_id": rid, "reward": rw["reward"], "reason": rw["reason"],
                                    "trace_chars": len(run["trace"]), "sha256": digest}) + "\n")
            f.flush()
            print(f"  {min(i + BATCH, len(items))}/{len(items)}", file=sys.stderr)


def route(a, here):
    served = os.path.join(here, "served")
    os.makedirs(served, exist_ok=True)
    idx = os.path.join(here, f"routes-fold{a.fold}.json")
    routes = json.load(open(idx)) if os.path.exists(idx) else {}
    targets = {r["instance_id"]: r for r in _jsonl(LITE)}   # only the Lite mini is run (the evaluation protocol)
    todo = sorted(t for t in targets if t not in routes)
    print(f"fold {a.fold}: {len(todo)} targets to route", file=sys.stderr)
    for i, t in enumerate(todo):
        t0 = time.time()
        got = _post(a.url, "/advice", {"question": question(targets[t])})
        ms = round(1000 * (time.time() - t0))
        text = f"Situation: `{got['situation']}`\n\n{got['advice']}" if got.get("advice") else NO_ADVICE
        with open(os.path.join(served, f"{t}.md"), "w") as f:
            f.write(text.rstrip() + "\n")
        routes[t] = {"fold": a.fold, "situation": got.get("situation"), "ms": ms}
        with open(idx, "w") as f:
            json.dump(routes, f, indent=0, sort_keys=True)
            f.write("\n")
        if (i + 1) % 25 == 0:
            print(f"  {i + 1}/{len(todo)}", file=sys.stderr)


def export(a, here):
    """The learned advice as memstore keeps it: the index, the map and every note the index names."""
    out = os.path.join(here, "notes", f"fold{a.fold}")
    os.makedirs(out, exist_ok=True)
    for doc in ("advice/index", "advice/map"):
        text = _tool(a.url, "get_episode", {"document": doc})
        with open(os.path.join(out, doc.split("/")[1] + (".json" if doc.endswith("map") else ".md")), "w") as f:
            f.write(text.rstrip() + "\n")
    keys = re.findall(r"^- `([^`]+)`", open(os.path.join(out, "index.md")).read(), re.M)
    for k in keys:
        text = _tool(a.url, "get_episode", {"document": f"advice/{k}"})
        with open(os.path.join(out, k.replace("/", "__") + ".md"), "w") as f:
            f.write(text.rstrip() + "\n")
    print(f"fold {a.fold}: {len(keys)} notes -> {out}", file=sys.stderr)


def show(a, here):
    history = {r["instance_id"]: r for r in _jsonl(HISTORY)}
    got = graded(a.session, a.bench)
    run, rw = payload(a.fold, history, SOURCES[a.bench][1](got), *got[a.fold])
    print(json.dumps({**run, **rw}, indent=1))


def main(here, argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["record", "route", "export", "show"])
    ap.add_argument("fold", help="1: one learn, no folds (no historical task is a target); a task id for show")
    ap.add_argument("--session", help="the session of graded practice runs")
    ap.add_argument("--bench", default="swe-context-practice", choices=sorted(SOURCES),
                    help="swe-context-practice: Haiku's own runs (the advice's); swe-context-history: the recorded "
                         "Luna attempts, graded (a reference)")
    ap.add_argument("--url", default=os.environ.get("MEMSTORE_URL", "http://127.0.0.1:9540"))
    a = ap.parse_args(argv)
    {"record": record, "route": route, "export": export, "show": show}[a.cmd](a, here)
