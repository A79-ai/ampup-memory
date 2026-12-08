#!/usr/bin/env python3
"""memstore's advice on τ²-bench banking: record Haiku's scored practice runs, then route each task to its note.

The practice runs are the two Haiku 5.5 mini sessions' conversations (arms `files` and `bm25`, 2 runs each, the
same agent and customer as the scored arms, no memory and no advice). Folds are the cross-fit in
evals/splits/tau2-banking/folds.json: groups of tasks that share their required documents, dealt three ways. Fold k's
store learns only from runs of tasks outside fold k, and serves fold k's tasks, so no task's advice comes from its
own runs or from a task that needs the same documents.

For each practice run, `record` keeps:
- the task: the customer's opening message, which is also the question `get_advice` is asked with;
- a condensed trace: the customer's and agent's lines, cut short, and every tool call. Both arms' lookups read as
  one kind of step: `KB_search` (bm25) and the `files` arm's grep and cat both become "lookup", with the documents
  they reached, so the two arms' runs teach the same thing;
- the outcome: the account changes the conversation made (by the agent or the customer) and how it ended;
- the reward, +1 when τ² passes the conversation, else -1, with a reason naming the expected changes that were
  missed and the unexpected ones made, as a supervisor's review would. Customer names, ids and numbers are left out.

`route` asks memstore's `get_advice` (POST /advice) for every task of the fold with the task's recorded opening,
and writes what it answers to served/<task>.md, as the MCP tool prints it; the situation and routing time go to
routes-fold<k>.json. The ampup-goal arm puts that file in the agent's system prompt.

    python3 advice_runs.py record <fold> --url <the fold's memstore>
    python3 advice_runs.py route <fold> --url <the fold's memstore>
    python3 advice_runs.py export <fold> --url <the fold's memstore>    # the learned notes, to notes/fold<k>/
    python3 advice_runs.py show <task> [--session S --arm A --run N]  # what `record` would send, no server
"""
import argparse
import glob
import hashlib
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", ".."))
FOLDS = os.path.join(ROOT, "evals", "splits", "tau2-banking", "folds.json")
PRACTICE = [os.path.join(ROOT, "results", "tau2-banking", s) for s in
            ("2026-10-20-mini-tau2-files-bm25", "2026-10-20-mini-tau2-openrouter")]
PRACTICE_ARMS = ("files", "bm25")
# Tasks with no Haiku run (the mini's dead tasks) are routed with an opening from EX12's baseline
OPENINGS_ELSEWHERE = os.path.join(ROOT, "results", "tau2-banking", "ex12-sol61", "traces", "none")
SERVED = os.path.join(HERE, "served")
RUNS = os.path.join(HERE, "runs")
NO_ADVICE = "No advice for this kind of request."

MAX_TRACE = 3_000      # the advice learner reads a trace's last 3,000 characters
MAX_REASON = 500       # memstore's limit on a reward's reason
LINE = 200             # characters kept of a customer or agent line
TITLES = 3             # documents named per lookup
READS = ("get_", "list_", "KB_search", "shell")
PRIVATE = re.compile(r"(name|_id$|^id$|email|phone|address|account_number|card_number|income|ssn|dob|birth)", re.I)


def _one_line(s):
    return re.sub(r"\s+", " ", s or "").strip()


def _scrub(s):
    """A conversation line without the customer's email, phone, card or account numbers."""
    s = re.sub(r"[\w.+-]+@[\w-]+\.[\w.]+", "<email>", s)
    return re.sub(r"\d[\d\- ]{5,}\d", "<number>", s)


def _cut(s, n):
    return s if len(s) <= n else s[: n - 1] + "…"


def _args(args):
    """The arguments that carry policy (card type, shipping, subscription), not the customer's identity."""
    out = []
    for k, v in (args or {}).items():
        if PRIVATE.search(k) or isinstance(v, (dict, list)) or v in ("", None):
            continue
        if isinstance(v, str) and re.search(r"\d{4,}", v):
            continue
        out.append(f"{k}={v}")
    return ", ".join(out)


def _call(tc):
    """(name, rendered) of a tool call, a discoverable tool's call shown as the tool it calls."""
    name, args = tc["name"], tc.get("arguments") or {}
    if name in ("call_discoverable_agent_tool", "call_discoverable_user_tool"):
        inner = args.get("tool_name") or args.get("name") or "?"
        inner_args = args.get("arguments") or args.get("args") or {}
        if isinstance(inner_args, str):
            try:
                inner_args = json.loads(inner_args)
            except ValueError:
                inner_args = {}
        return inner, f"{inner}({_args(inner_args)})"
    if name in ("unlock_discoverable_agent_tool", "give_discoverable_user_tool"):
        return name, f"{name}({args.get('tool_name') or args.get('name') or ''})"
    return name, f"{name}({_args(args)})"


def _docs(text):
    """Document titles a lookup reached: KB_search's numbered titles, or the `# Title` lines of files read."""
    titles = re.findall(r"^\d+\. (.+)$", text or "", re.M) or re.findall(r"^# (.+)$", text or "", re.M)
    if not titles:
        titles = [os.path.splitext(os.path.basename(p))[0] for p in re.findall(r"\./?(doc_[\w()\-]+)\.md", text or "")]
    seen = []
    for t in titles:
        t = _one_line(t)
        if t and t not in seen:
            seen.append(t)
    return seen


def _lookup(tc, result):
    args = tc.get("arguments") or {}
    if tc["name"] == "KB_search":
        what = f'"{_cut(_one_line(args.get("query")), 80)}"'
    else:
        cmd = args.get("command") or ""
        pats = re.findall(r"grep[^|;]*?['\"]([^'\"]+)['\"]", cmd)
        what = ("grep " + "; ".join(f'"{_cut(p, 40)}"' for p in pats[:3])) if pats else "read files"
    docs = _docs(result)
    more = f" (+{len(docs) - TITLES})" if len(docs) > TITLES else ""
    return f"lookup {what} -> " + ("; ".join(_cut(d, 70) for d in docs[:TITLES]) + more if docs else "nothing")


def opening(trace):
    for m in trace["messages"]:
        if m["role"] == "user" and (m.get("content") or "").strip():
            return m["content"].strip()
    return ""


def condense(trace):
    """Per message: the customer's and agent's lines, cut short, and the tool calls, with lookups summarized."""
    results = {m.get("id"): m.get("content") for m in trace["messages"] if m["role"] == "tool"}
    lines, first = [], True
    for m in trace["messages"]:
        role = m["role"]
        if role == "tool":
            continue
        who = "Customer" if role == "user" else "Agent"
        text = _one_line(m.get("content"))
        if role == "user" and first and text:
            first = False      # the opening is the task itself
        elif text and text != "###STOP###" and text != "Hi! How can I help you today?":
            lines.append(f"{who}: {_cut(_scrub(text), LINE)}")
        for tc in m.get("tool_calls") or []:
            if tc["name"] in ("KB_search", "shell"):
                lines.append(f"{who}: " + _lookup(tc, results.get(tc.get("id"))))
            else:
                lines.append(f"{who} called " + _call(tc)[1])
    text = "\n".join(lines)
    if len(text) <= MAX_TRACE:
        return text or "(no steps)"
    # The learner reads the end: drop lines from the middle, keeping the start and the decisive end
    head, tail = lines[:4], lines[4:]
    while tail and len("\n".join(head + ["…"] + tail)) > MAX_TRACE:
        tail.pop(0)
    return "\n".join(head + [f"… ({len(lines) - len(head) - len(tail)} steps left out)"] + tail)


def writes(trace):
    out = []
    for m in trace["messages"]:
        for tc in m.get("tool_calls") or []:
            name, shown = _call(tc)
            if not name.startswith(READS) and tc["name"] not in READS:
                out.append(("customer" if m["role"] == "user" else "agent", name, shown))
    return out


def outcome(trace):
    done = writes(trace)
    made = "; ".join(f"{who}: {shown}" for who, _, shown in done) or "no account changes"
    return _cut(f"Changes made: {made}. Ended: {trace.get('termination_reason')}.", 2000)


def verdict(trace):
    """(reward, reason): +1 when τ² passes the conversation, else -1, with what it expected and what was done."""
    ri = trace.get("reward_info") or {}
    right = (ri.get("reward") or 0) >= 1
    checks = ri.get("action_checks") or []
    exp = [c for c in checks if c.get("tool_type") != "read"]

    def shown(c):
        who = "the customer" if c["action"].get("requestor") == "user" else "the agent"
        return f"{who}: {_call({'name': c['action']['name'], 'arguments': c['action'].get('arguments')})[1]}"

    if right:
        reason = "Right: the accounts ended as policy requires" + (
            f" ({'; '.join(shown(c) for c in exp)})." if exp else ".")
        return 1, _cut(reason, MAX_REASON)
    missed = [shown(c) for c in exp if not c.get("action_match")]
    want = {_call({"name": c["action"]["name"], "arguments": c["action"].get("arguments")})[0] for c in exp}
    extra = [s for _, n, s in writes(trace) if n not in want]
    parts = []
    if missed:
        parts.append("expected but not done right: " + "; ".join(missed))
    if extra:
        parts.append("done but not expected: " + "; ".join(extra))
    if not (ri.get("db_check") or {}).get("db_match", True):
        parts.append("the accounts didn't end as policy requires")
    return -1, _cut("Wrong: " + ("; ".join(parts) or "the conversation failed the task") + ".", MAX_REASON)


def payload(trace):
    reward, reason = verdict(trace)
    return {"task": opening(trace), "trace": condense(trace), "outcome": outcome(trace)}, \
        {"reward": reward, "reason": reason}


def practice():
    """Every practice run: (task id, session, arm, run, trace path)."""
    out = []
    for s in PRACTICE:
        for arm in PRACTICE_ARMS:
            for p in sorted(glob.glob(os.path.join(s, "traces", arm, "run*", "task_*.json"))):
                out.append((os.path.basename(p)[:-5], os.path.basename(s), arm, p.split(os.sep)[-2], p))
    return out


def folds():
    return {int(k): v for k, v in json.load(open(FOLDS))["folds"].items()}


def question(task):
    """The task's recorded opening: its first Haiku practice run's, else EX12's."""
    for _, _, _, _, p in (r for r in practice() if r[0] == task):
        q = opening(json.load(open(p)))
        if q:
            return q
    for p in sorted(glob.glob(os.path.join(OPENINGS_ELSEWHERE, "run*", f"{task}.json"))):
        q = opening(json.load(open(p)))
        if q:
            return q
    raise SystemExit(f"{task}: no recorded opening")


def _post(url, path, body, timeout=600):
    req = urllib.request.Request(url.rstrip("/") + path, data=json.dumps(body).encode(), method="POST",
                                 headers={"content-type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def _tool(url, name, args):
    got = _post(url, "/mcp", {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": {"name": name, "arguments": args}})
    if "error" in got:
        raise SystemExit(f"{name}: {got['error']}")
    return "".join(c.get("text", "") for c in got["result"].get("content") or [])


def record(a):
    """The fold's practice runs: in one batch where memstore takes one (`POST /runs {runs}` with
    the reward inline, two commits), else one run and one reward at a time (three commits a run)."""
    scored = set(folds()[a.fold])
    os.makedirs(RUNS, exist_ok=True)
    log = os.path.join(RUNS, f"fold{a.fold}.jsonl")
    done = {json.loads(l)["key"] for l in open(log)} if os.path.exists(log) else set()
    todo = [r for r in practice() if r[0] not in scored and "/".join(r[:4]) not in done]
    print(f"fold {a.fold}: {len(done)} recorded, {len(todo)} to record", file=sys.stderr)
    items = [(r, *payload(json.load(open(r[4])))) for r in todo]
    ids = _record_batch(a.url, [{**run_, **rw} for _, run_, rw in items]) if items else []
    with open(log, "a") as f:
        for i, ((task, session, arm, run, _), run_, rw) in enumerate(items):
            rid = ids[i] if ids else _post(a.url, "/runs", run_)["run_id"]
            if not ids:
                _post(a.url, "/runs/reward", {"run_id": rid, **rw})
            digest = hashlib.sha256(json.dumps([run_, rw], sort_keys=True).encode()).hexdigest()
            f.write(json.dumps({"key": "/".join((task, session, arm, run)), "task": task, "run_id": rid,
                                "reward": rw["reward"], "reason": rw["reason"], "trace_chars": len(run_["trace"]),
                                "sha256": digest}) + "\n")
            f.flush()
            if not ids and (i + 1) % 50 == 0:
                print(f"  {i + 1}/{len(items)}", file=sys.stderr)


BATCH = 1000   # memstore's most runs a request


def _record_batch(url, runs):
    """Run ids for `runs` recorded in batches with their rewards, or [] when this memstore records one at a time."""
    ids = []
    for i in range(0, len(runs), BATCH):
        try:
            ids += _post(url, "/runs", {"runs": runs[i:i + BATCH]})["run_ids"]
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
    todo = [t for t in folds()[a.fold] if t not in routes]
    print(f"fold {a.fold}: {len(todo)} tasks to route", file=sys.stderr)
    for t in todo:
        t0 = time.time()
        got = _post(a.url, "/advice", {"question": question(t)})
        ms = round(1000 * (time.time() - t0))
        text = f"Situation: `{got['situation']}`\n\n{got['advice']}" if got.get("advice") else NO_ADVICE
        with open(os.path.join(SERVED, f"{t}.md"), "w") as f:
            f.write(text.rstrip() + "\n")
        routes[t] = {"fold": a.fold, "situation": got.get("situation"), "ms": ms, "chars": len(text)}
        with open(idx, "w") as f:
            json.dump(routes, f, indent=0, sort_keys=True)
            f.write("\n")


def export(a):
    """The fold's advice as memstore keeps it: the index, the map and every note the index names."""
    out = os.path.join(HERE, "notes", f"fold{a.fold}")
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
    print(f"fold {a.fold}: {len(keys)} index entries -> {out}", file=sys.stderr)


def show(a):
    want = [r for r in practice() if r[0] == a.fold and (not a.session or r[1] == a.session)
            and (not a.arm or r[2] == a.arm) and (not a.run or r[3] == a.run)]
    if not want:
        raise SystemExit(f"no practice run of {a.fold}")
    run, rw = payload(json.load(open(want[0][4])))
    print(json.dumps({"from": "/".join(want[0][1:4]), **run, **rw}, indent=1, ensure_ascii=False))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["record", "route", "export", "show"])
    ap.add_argument("fold", help="1, 2 or 3 (a task id for show)")
    ap.add_argument("--url", default=os.environ.get("MEMSTORE_URL", "http://127.0.0.1:8097"))
    ap.add_argument("--session")
    ap.add_argument("--arm")
    ap.add_argument("--run")
    a = ap.parse_args()
    if a.cmd != "show":
        a.fold = int(a.fold)
    {"record": record, "route": route, "export": export, "show": show}[a.cmd](a)


if __name__ == "__main__":
    main()
