#!/usr/bin/env python3
"""memstore's advice on ORCA-bench: record the baseline's practice runs, then route each scored task to its note.

The practice runs are Sonnet 5.5's own graded trials (2026-10-22-full-orca-sonnet-sub, `claude -p`, judged by Codex
gpt-6.1-sol): terminus-2 with the source code and the telemetry, no memory. ampup-nogoal-1's copy, which learned from
Haiku 5.5's full755-gcp, with only the practice runs changed. For each trial in a fold's learning set (split/fold<k>_learn.txt), `record` keeps:
- the task: the task's own text up to its report rules (the reported issue, when, the tools), which is also the
  question `get_advice` is asked with;
- a condensed trace: per step, the agent's own analysis line and its commands (the report it wrote is left out
  of the trace and kept as the outcome);
- the outcome: the report it wrote, or that it wrote none;
- the reward, +1 or -1 by the benchmark's own verdict (an incident: every root-cause flag named; a control: no
  incident claimed), with a reason naming the expected root causes, as a user's or on-call review's feedback would.

`route` asks memstore's `get_advice` (POST /advice) for every task the fold scores (split/fold<k>_score.txt) with
the same question, and writes what it answers to served/<task>.md, exactly as the MCP tool prints it, and the
situation and routing time to routes-fold<k>.json. The arm's
`get_advice` command prints that file inside the task's container.

    python3 advice_runs.py record <fold> --tasks-dir <orca-bench tasks> --url <the fold's memstore>
    python3 advice_runs.py route <fold> --tasks-dir <orca-bench tasks> --url <the fold's memstore>
    python3 advice_runs.py export <fold> --url <the fold's memstore>          # the learned notes, to notes/fold<k>/
    python3 advice_runs.py show <task> --tasks-dir <orca-bench tasks>         # what `record` would send, no server
--org names a workspace (x-memstore-org) when the server serves several; a `serve --local` store needs none.
"""
import argparse
import datetime
import hashlib
import json
import os
import re
import sys
import time
import tomllib
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
BASE = os.path.join(ROOT, "results", "orca-bench", "2026-10-22-full-orca-sonnet-sub", "none.jsonl")
SPLIT = os.path.join(HERE, "split")
SERVED = os.path.join(HERE, "served")
RUNS = os.path.join(HERE, "runs")
NO_ADVICE = "No advice for this kind of question."

MAX_TRACE = 20_000     # memstore's limit on a run's trace
MAX_REASON = 500       # and on a reward's reason
ANALYSIS = 240         # characters of each step's analysis line kept
COMMAND = 160          # characters of each command kept
COMMANDS = 4           # commands kept per step


def question(tasks_dir, task):
    """The task as the agent reads it, up to its report rules: the same for every task, so left out."""
    text = open(os.path.join(tasks_dir, task, "instruction.md")).read()
    i = text.find("## Instructions")
    if i < 0:
        raise SystemExit(f"{task}: no '## Instructions' heading")
    return text[:i].strip()


def _one_line(s):
    return re.sub(r"\s+", " ", s or "").strip()


def _cut(s, n):
    return s if len(s) <= n else s[: n - 1] + "…"


def condense(trajectory):
    """Per agent step: its analysis line and its commands. The report it writes is the outcome, not the trace."""
    out = []
    for st in trajectory.get("steps") or []:
        if st.get("source") != "agent":
            continue
        msg = _one_line(st.get("message"))
        msg = re.sub(r"^Analysis:\s*", "", msg).split(" Plan:")[0]
        cmds = []
        for c in st.get("tool_calls") or []:
            if c.get("function_name") != "bash_command":
                continue
            k = (c.get("arguments") or {}).get("keystrokes") or ""
            if "/app/report.md" in k and ("<<" in k or ">" in k.split("/app/report.md")[0][-3:]):
                cmds.append("(writes /app/report.md)")
            else:
                cmds.append(_cut(_one_line(k), COMMAND))
        if not msg and not cmds:
            continue
        line = f"[{len(out) + 1}] {_cut(msg, ANALYSIS)}"
        shown = cmds[:COMMANDS] + ([f"(+{len(cmds) - COMMANDS} more commands)"] if len(cmds) > COMMANDS else [])
        out.append(line + "".join(f"\n  $ {c}" for c in shown))
    text = "\n".join(out)
    # memstore keeps 20,000 characters; the advisor reads the end, so a long run keeps its last steps.
    while len(text) > MAX_TRACE:
        out = out[1:]
        text = "(earlier steps left out)\n" + "\n".join(out)
    return text or "(no steps)"


def _hhmm(iso):
    t = datetime.datetime.fromisoformat(iso.replace("Z", "+00:00")).astimezone(datetime.timezone.utc)
    return t.strftime("%H:%M UTC")


def verdict(tasks_dir, task, trial):
    """(reward, reason): +1 when the benchmark counts the trial right, else -1, with what was expected."""
    meta = tomllib.load(open(os.path.join(tasks_dir, task, "task.toml"), "rb"))["metadata"]
    src = "rejudge" if os.path.exists(os.path.join(trial, "rejudge", "reward.json")) else "verifier"
    rew = json.load(open(os.path.join(trial, src, "reward.json")))
    det = json.load(open(os.path.join(trial, src, "reward-details.json")))
    events = sorted(meta.get("events") or [], key=lambda e: e["event_time"])
    if not events:
        right = rew.get("reward") == 1.0
        return (1 if right else -1), (
            "Right: no incident began in the reported window, and the report claimed none." if right else
            "Wrong: no incident began in the reported window (a healthy control); the report claimed one, a false alarm.")
    right = rew.get("rca_accuracy") == 1
    causes = ", ".join(f"feature flag {e['root_cause']} changed at {_hhmm(e['event_time'])}" for e in events)
    rubrics = (det.get("nested") or {}).get("rubrics") or []
    named = sum(bool(r.get("feature_flag_match")) for r in rubrics)
    scores = "/".join(str(r.get("score")) for r in rubrics)
    if right:
        reason = f"Right: the report named every root cause: {causes}."
    else:
        empty = not open(os.path.join(trial, "verifier", "report.md")).read().strip() \
            if os.path.exists(os.path.join(trial, "verifier", "report.md")) else True
        miss = "it wrote no report (concluded no incident)" if empty else \
            f"it named {named} of {len(rubrics)} root-cause flags (judge scores {scores} of 3)"
        reason = f"Wrong: expected root causes: {causes}; {miss}."
    return (1 if right else -1), _cut(reason, MAX_REASON)


def _trials():
    out = {}
    for line in open(BASE):
        r = json.loads(line)
        if r["metrics"].get("depth") is not None:
            # the graded trial is the row's own (its trace's), not a failed attempt kept beside it
            out[r["task"]] = os.path.dirname(os.path.dirname(os.path.join(ROOT, r["trace"])))
    return out


def payload(tasks_dir, task, trial):
    traj = json.load(open(os.path.join(trial, "agent", "trajectory.json")))
    rp = os.path.join(trial, "verifier", "report.md")
    report = open(rp).read().strip() if os.path.exists(rp) else ""
    reward, reason = verdict(tasks_dir, task, trial)
    run = {"task": question(tasks_dir, task), "trace": condense(traj),
           "outcome": report or "(no report: concluded there was no incident)"}
    return run, {"reward": reward, "reason": reason}


def _post(url, org, path, body, timeout=600):
    headers = {"content-type": "application/json", **({"x-memstore-org": org} if org else {})}
    req = urllib.request.Request(url.rstrip("/") + path, data=json.dumps(body).encode(), method="POST",
                                 headers=headers)
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def _tool(url, org, name, args):
    """One MCP tool call's text."""
    got = _post(url, org, "/mcp", {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                    "params": {"name": name, "arguments": args}})
    if "error" in got:
        raise SystemExit(f"{name}: {got['error']}")
    return "".join(c.get("text", "") for c in got["result"].get("content") or [])


def _ids(name):
    return [l.strip() for l in open(os.path.join(SPLIT, name)) if l.strip()]


def record(a):
    """The fold's practice runs: in one batch where memstore takes one (engine change #215: `POST /runs {runs}` with
    the reward inline, two commits), else one run and one reward at a time (three commits a run)."""
    trials = _trials()
    os.makedirs(RUNS, exist_ok=True)
    log = os.path.join(RUNS, f"fold{a.fold}.jsonl")
    done = {json.loads(l)["task"] for l in open(log)} if os.path.exists(log) else set()
    todo = [t for t in _ids(f"fold{a.fold}_learn.txt") if t not in done]
    print(f"fold {a.fold}: {len(done)} recorded, {len(todo)} to record into {a.org}", file=sys.stderr)
    items = [(t, *payload(a.tasks_dir, t, trials[t])) for t in todo]
    ids = _record_batch(a.url, a.org, [{**run, **rw} for _, run, rw in items]) if items else []
    with open(log, "a") as f:
        for i, (t, run, rw) in enumerate(items):
            rid = ids[i] if ids else _post(a.url, a.org, "/runs", run)["run_id"]
            if not ids:
                _post(a.url, a.org, "/runs/reward", {"run_id": rid, **rw})
            digest = hashlib.sha256(json.dumps([run, rw], sort_keys=True).encode()).hexdigest()
            f.write(json.dumps({"task": t, "run_id": rid, "reward": rw["reward"], "reason": rw["reason"],
                                "trace_chars": len(run["trace"]), "sha256": digest}) + "\n")
            f.flush()
            if not ids and (i + 1) % 25 == 0:
                print(f"  {i + 1}/{len(items)}", file=sys.stderr)


BATCH = 1000   # memstore's most runs a request


def _record_batch(url, org, runs):
    """Run ids for `runs` recorded in batches with their rewards, or [] when this memstore records one at a time."""
    ids = []
    for i in range(0, len(runs), BATCH):
        try:
            ids += _post(url, org, "/runs", {"runs": runs[i:i + BATCH]})["run_ids"]
        except urllib.error.HTTPError as e:
            if i == 0 and e.code in (400, 413):   # a memstore before #215 reads the batch as one run without a task,
                print("this memstore records one run at a time", file=sys.stderr)   # or refuses its size
                return []
            raise
        except (urllib.error.URLError, ConnectionError) as e:
            # a memstore before #215 may also refuse a batch over its body limit by closing the connection before
            # reading it: nothing is recorded, so the runs go one at a time
            if i == 0:
                print(f"this memstore records one run at a time ({e})", file=sys.stderr)
                return []
            raise
    return ids


def route(a):
    os.makedirs(SERVED, exist_ok=True)
    idx = os.path.join(HERE, f"routes-fold{a.fold}.json")
    routes = json.load(open(idx)) if os.path.exists(idx) else {}
    todo = [t for t in _ids(f"fold{a.fold}_score.txt") if t not in routes]
    print(f"fold {a.fold}: {len(todo)} tasks to route through {a.org}", file=sys.stderr)
    for i, t in enumerate(todo):
        t0 = time.time()
        got = _post(a.url, a.org, "/advice", {"question": question(a.tasks_dir, t)})
        ms = round(1000 * (time.time() - t0))
        text = f"Situation: `{got['situation']}`\n\n{got['advice']}" if got.get("advice") else NO_ADVICE
        with open(os.path.join(SERVED, f"{t}.md"), "w") as f:
            f.write(text.rstrip() + "\n")
        routes[t] = {"fold": a.fold, "situation": got.get("situation"), "ms": ms}
        with open(idx, "w") as f:
            json.dump(routes, f, indent=0, sort_keys=True)
            f.write("\n")
        if (i + 1) % 25 == 0:
            print(f"  {i + 1}/{len(todo)}", file=sys.stderr)


def export(a):
    """The fold's advice as memstore keeps it: the index, the map and every note the index names."""
    out = os.path.join(HERE, "notes", f"fold{a.fold}")
    os.makedirs(out, exist_ok=True)
    for doc in ("advice/index", "advice/map"):
        text = _tool(a.url, a.org, "get_episode", {"document": doc})
        with open(os.path.join(out, doc.split("/")[1] + (".json" if doc.endswith("map") else ".md")), "w") as f:
            f.write(text.rstrip() + "\n")
    index = open(os.path.join(out, "index.md")).read()
    keys = re.findall(r"^- `([^`]+)`", index, re.M)
    for k in keys:
        text = _tool(a.url, a.org, "get_episode", {"document": f"advice/{k}"})
        with open(os.path.join(out, k.replace("/", "__") + ".md"), "w") as f:
            f.write(text.rstrip() + "\n")
    print(f"fold {a.fold}: {len(keys)} notes -> {out}", file=sys.stderr)


def show(a):
    run, rw = payload(a.tasks_dir, a.fold, _trials()[a.fold])
    print(json.dumps({**run, **rw}, indent=1))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["record", "route", "export", "show"])
    ap.add_argument("fold", help="1 or 2 (a task id for show)")
    ap.add_argument("--tasks-dir")
    ap.add_argument("--url", default=os.environ.get("MEMSTORE_URL", "http://127.0.0.1:8096"))
    ap.add_argument("--org")
    a = ap.parse_args()
    if a.cmd != "export" and not a.tasks_dir:
        ap.error("--tasks-dir is required")
    {"record": record, "route": route, "export": export, "show": show}[a.cmd](a)


if __name__ == "__main__":
    main()
