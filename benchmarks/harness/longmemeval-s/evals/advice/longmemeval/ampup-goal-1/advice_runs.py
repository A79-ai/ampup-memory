#!/usr/bin/env python3
"""memstore's advice on LongMemEval-S: record Haiku's judged practice runs on the dev questions, then route each mini
question to its note.

The practice runs are Haiku 5.5's `none` answers (every session of the history in context, no memory, no advice) to
the 101 dev questions, judged after the run by LongMemEval's own prompt through Codex (session
lme-dev-practice-none-1). No dev question is scored and none shares a question with the mini, so there is one "fold":
the store learns from every dev run and routes every mini question (APPLES.md 6).

For each practice run, `record` keeps:
- the task: the question, which is also what `get_advice` is asked with when routing;
- the trace: the question's type (LongMemEval's own label), its date, what the answerer read (the size of the history)
  and its answer, cut short;
- the outcome: the answer;
- the reward, +1 when the judge said the answer is right, else -1, with a reason naming the expected answer.

`route` asks memstore's `get_advice` (POST /advice) for every mini question with the question's text, and writes what
it answers to served/<question id>.md, as the MCP tool prints it; the situation and routing time go to
routes-fold1.json. The AmpUp arm puts that file in the answer prompt, ahead of its memory.

    python3 advice_runs.py record 1 --url <the store's memstore>
    python3 advice_runs.py route 1 --url <the store's memstore>
    python3 advice_runs.py export 1 --url <the store's memstore>   # the learned notes, to notes/fold1/
    python3 advice_runs.py show <question id>                      # what `record` would send, no server
    python3 advice_runs.py scan [--redact]                         # every served note checked for its question's answer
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
sys.path.insert(0, ROOT)
PRACTICE = os.path.join(ROOT, "results", "longmemeval", "lme-dev-practice-none-1")
PRACTICE_ARMS = ("none",)
MINI = os.path.join(ROOT, "evals", "splits", "longmemeval", "mini.txt")
SERVED = os.path.join(HERE, "served")
RUNS = os.path.join(HERE, "runs")
NO_ADVICE = "No advice for this kind of question."

MAX_TRACE = 3_000      # the advice learner reads a trace's last 3,000 characters
MAX_REASON = 500       # memstore's limit on a reward's reason
ANSWER = 1_200         # characters kept of an answer in the trace
GOLD = 300             # characters kept of the expected answer in a reason


def _one_line(s):
    return re.sub(r"\s+", " ", str(s or "")).strip()


def _cut(s, n):
    return s if len(s) <= n else s[: n - 1] + "…"


def practice():
    """Every judged practice run: (question id, session, arm, run, trace path)."""
    out = []
    for arm in PRACTICE_ARMS:
        for p in sorted(glob.glob(os.path.join(PRACTICE, "traces", arm, "run*", "*.json"))):
            out.append((os.path.basename(p)[:-5], os.path.basename(PRACTICE), arm, p.split(os.sep)[-2], p))
    return out


def folds():
    with open(MINI) as f:
        return {1: [line.strip() for line in f if line.strip()]}


def payload(t):
    """(run, reward) for one judged practice run."""
    if t.get("correct") is None:
        raise SystemExit(f"{t['question_id']}: not judged yet (python -m evals judge longmemeval --session "
                         f"{os.path.basename(PRACTICE)})")
    kb = round((t.get("context_chars") or 0) / 1000)
    trace = (f"Question type: {t['type']}. Asked on {t['question_date']}.\n"
             f"Read: the full history, every past session in date order ({kb}k characters), no memory and no advice.\n"
             f"Answer: {_cut(_one_line(t['answer']), ANSWER)}")
    gold = _cut(_one_line(t["gold"]), GOLD)
    if t["correct"]:
        reason = f"Right: the answer matches the expected one ({gold})."
    elif t["question_id"].endswith("_abs"):
        reason = f"Wrong: the history doesn't hold this, so the answer should have said so ({gold})."
    else:
        reason = f"Wrong: the expected answer is {gold}."
    return ({"task": t["question"], "trace": _cut(trace, MAX_TRACE), "outcome": _cut(_one_line(t["answer"]), 2000)},
            {"reward": 1 if t["correct"] else -1, "reason": _cut(reason, MAX_REASON)})


def question(qid):
    from evals.adapters import longmemeval as L
    return L.questions()[qid]["question"]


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


BATCH = 1000   # memstore's most runs a request


def _record_batch(url, runs):
    """Run ids for `runs` recorded in batches with their rewards, or [] when this memstore records one at a time."""
    ids = []
    for i in range(0, len(runs), BATCH):
        try:
            ids += _post(url, "/runs", {"runs": runs[i:i + BATCH]})["run_ids"]
        except urllib.error.HTTPError as e:
            if i == 0 and e.code == 400:   # a memstore before #215 reads the batch as one run without a task
                print("this memstore records one run at a time", file=sys.stderr)
                return []
            raise
    return ids


def record(a):
    scored = set(folds()[a.fold])
    os.makedirs(RUNS, exist_ok=True)
    log = os.path.join(RUNS, f"fold{a.fold}.jsonl")
    done = {json.loads(line)["key"] for line in open(log)} if os.path.exists(log) else set()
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


def route(a):
    os.makedirs(SERVED, exist_ok=True)
    idx = os.path.join(HERE, f"routes-fold{a.fold}.json")
    routes = json.load(open(idx)) if os.path.exists(idx) else {}
    todo = [t for t in folds()[a.fold] if t not in routes]
    print(f"fold {a.fold}: {len(todo)} questions to route", file=sys.stderr)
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
    """The advice as memstore keeps it: the index, the map and every note the index names."""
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


def _norm(s):
    return " " + re.sub(r"[^a-z0-9]+", " ", str(s).lower()).strip() + " "


def leaks(qid, text):
    """What of a mini question's expected answer its served note holds: the whole answer (a short one, as words), or
    any run of 6 of its words (a long one, such as a preference rubric)."""
    from evals.adapters import longmemeval as L
    gold = _norm(L.questions()[qid]["answer"])
    body = _norm(text)
    words = gold.split()
    if len(words) <= 6:
        return [gold.strip()] if gold.strip() and gold in body else []
    return sorted({" ".join(words[i:i + 6]) for i in range(len(words) - 5) if f" {' '.join(words[i:i + 6])} " in body})


NUMBER = re.compile(r"^(\d+([.,]\d+)?|zero|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|"
                    r"thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen|twenty|hundred|thousand)$")


def scan(a):
    """Every served note checked for its own question's expected answer. A served note is the text of its situation,
    the same for every question routed there, learned from dev runs and compiled from dev histories alone, so a match
    is a coincidence; still, a name or phrase that answers the question would hand the answerer its answer. So:
    - a number (digits or a number word) is listed as a coincidence and left: it is a step's number or an example's
      count in text every question of the situation gets;
    - anything else is replaced by `[…]` in that question's file alone (`--redact`), and listed.
    leaks.json records both. Exits non-zero while an unredacted non-number match is left."""
    out = {"numbers_left": {}, "redacted": {}, "left": {}}
    for qid in folds()[1]:
        p = os.path.join(SERVED, f"{qid}.md")
        if not os.path.exists(p):
            continue
        text = open(p).read()
        for hit in leaks(qid, text):
            if NUMBER.match(hit):
                out["numbers_left"][qid] = hit
            elif a.redact:
                from evals.adapters import longmemeval as L
                gold = str(L.questions()[qid]["answer"]).strip()
                text, n = re.subn(r"(?<![A-Za-z0-9])" + re.escape(gold) + r"(?![A-Za-z0-9])", "[…]", text, flags=re.I)
                if not n:   # the match was across punctuation or spacing: replace the words as normalized
                    words = [re.escape(w) for w in hit.split()]
                    text, n = re.subn(r"(?<![A-Za-z0-9])" + r"[^A-Za-z0-9]+".join(words) + r"(?![A-Za-z0-9])", "[…]",
                                      text, flags=re.I)
                with open(p, "w") as f:
                    f.write(text)
                out["redacted"][qid] = {"answer": hit, "occurrences": n}
            else:
                out["left"][qid] = hit
    if a.redact:
        with open(os.path.join(HERE, "leaks.json"), "w") as f:
            json.dump(out, f, indent=1, sort_keys=True)
            f.write("\n")
    print(json.dumps({"served": len(glob.glob(os.path.join(SERVED, "*.md"))), **out}, indent=1))
    return 1 if out["left"] else 0


def show(a):
    want = [r for r in practice() if r[0] == a.fold]
    if not want:
        raise SystemExit(f"no practice run of {a.fold}")
    run, rw = payload(json.load(open(want[0][4])))
    print(json.dumps({"from": "/".join(want[0][1:4]), **run, **rw}, indent=1, ensure_ascii=False))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["record", "route", "export", "show", "scan"])
    ap.add_argument("fold", nargs="?", default="1", help="1 (the only fold; a question id for show)")
    ap.add_argument("--url", default=os.environ.get("MEMSTORE_URL", "http://127.0.0.1:9131"))
    ap.add_argument("--redact", action="store_true", help="scan: replace a non-number answer in its own question's file")
    a = ap.parse_args()
    if a.cmd not in ("show", "scan"):
        a.fold = int(a.fold)
    sys.exit({"record": record, "route": route, "export": export, "show": show, "scan": scan}[a.cmd](a) or 0)


if __name__ == "__main__":
    main()
