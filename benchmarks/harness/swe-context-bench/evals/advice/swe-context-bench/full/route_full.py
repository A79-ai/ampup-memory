#!/usr/bin/env python3
"""SWE-ContextBench Full: route the targets the Lite mini never routed, on the AmpUp arms' own learned stores.

The Lite mini's AmpUp arms (goal-1, nogoal-1) learned one set of notes from Haiku 5.5's 1,006 graded practice runs on
the historical tasks, which no target shares, and routed only Lite's 99 targets (../advice_runs.py `route`). A Full
run serves 357 targets, so the other 258 need only routing: POST /advice on the same fold store (the archive taken
after the mini's routing, restored and served with every model step off but routing), with the target's issue as the
agent reads it in Full (`question`), MEMSTORE_ADVICE_EVIDENCE=0, routing model Claude Haiku 5.5. Nothing is recorded
or learned again.

The router's shortened keys are repaired as the mini's were (../../route_repair.py, served-repaired): when memstore
answers no advice and its log says the router named a key by its last part, the one key that name means is rendered
from the store's own documents, no model call. Each repair is logged.

    python3 route_full.py goal-1 rest --url http://127.0.0.1:9961 --serve-log <memstore serve log>
    python3 route_full.py goal-1 lite --url ... --serve-log ... --scratch <dir>    # calibration, never served

`rest` writes full/<arm>/served-routed/<task>.md for Full's targets outside Lite and full/<arm>/routes.json.
`lite` routes Lite's 99 again with Full's text, the same way, and writes full/<arm>/lite-reroute.json (each target's
situation now and in the mini's served-repaired file) and the answers to --scratch: how far routing through this
path (the claude -p shim, a store restored from the archive) reproduces the mini's routing. It is never served.
"""
import argparse
import hashlib
import json
import os
import re
import sys
import time
import urllib.error

HERE = os.path.dirname(os.path.abspath(__file__))
SWE = os.path.dirname(HERE)
sys.path.insert(0, SWE)
sys.path.insert(0, os.path.dirname(SWE))
import advice_runs as AR  # noqa: E402
import route_repair as RR  # noqa: E402

ROOT = AR.ROOT
FULL = os.path.join(ROOT, "swe-context-bench", "data", "full", "tasks.jsonl")
LITE_IDS = os.path.join(ROOT, "swe-context-bench", "data", "full", "lite_ids.txt")
ARMS = ("goal-1", "nogoal-1")
SITUATION = re.compile(r"^Situation: `([^`]+)`")


def lite_ids():
    return {l.strip() for l in open(LITE_IDS) if l.strip()}


def targets(which):
    """Full's targets as the agent reads them: `rest` (outside Lite) or `lite` (Lite's 99, Full's text)."""
    rows = {r["instance_id"]: r for r in AR._jsonl(FULL)}
    lite = lite_ids()
    history = {r["instance_id"] for r in AR._jsonl(AR.HISTORY)}
    if history & set(rows):
        raise SystemExit(f"a target is a practice task: {sorted(history & set(rows))[:3]}")
    keep = (lambda t: t not in lite) if which == "rest" else (lambda t: t in lite)
    return {t: rows[t] for t in sorted(rows) if keep(t)}


def situation(text):
    m = SITUATION.match(text)
    return m.group(1) if m else None


def ask(url, q, log, tries=3):
    """memstore's answer to one question, the router's shortened key repaired; (answer, repair record or None)."""
    for i in range(tries):
        at = os.path.getsize(log) if log and os.path.exists(log) else 0
        try:
            got = AR._post(url, "/advice", {"question": q})
        except (urllib.error.URLError, ConnectionError, TimeoutError) as e:
            if i + 1 == tries:
                raise
            print(f"  /advice failed ({e}); again in 30 s", file=sys.stderr)
            time.sleep(30)
            continue
        if got.get("advice"):
            return got, None
        said = RR.named_since(log, at)
        if said is None:
            return got, None
        fixed = RR.repair(RR.Memstore(url), said)
        rec = {"question_sha256": hashlib.sha256(q.encode()).hexdigest(), "named": said,
               "key": fixed[0] if fixed else None}
        return ({"situation": fixed[0], "advice": fixed[1]} if fixed else got), rec


def text_of(got):
    return (f"Situation: `{got['situation']}`\n\n{got['advice']}" if got.get("advice") else AR.NO_ADVICE).rstrip() + "\n"


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("arm", choices=ARMS)
    ap.add_argument("which", choices=["rest", "lite"])
    ap.add_argument("--url", required=True)
    ap.add_argument("--serve-log", required=True, help="the memstore server's log (the router's named keys)")
    ap.add_argument("--scratch", help="`lite`: where its answers go (outside the repo)")
    a = ap.parse_args(argv)
    out = os.path.join(HERE, a.arm)
    os.makedirs(os.path.join(out, "logs"), exist_ok=True)
    if a.which == "rest":
        served = os.path.join(out, "served-routed")
        idx = os.path.join(out, "routes.json")
    else:
        if not a.scratch:
            ap.error("lite needs --scratch")
        served = a.scratch
        idx = os.path.join(out, "lite-reroute.json")
    os.makedirs(served, exist_ok=True)
    routes = json.load(open(idx)).get("tasks", {}) if os.path.exists(idx) else {}
    todo = [(t, r) for t, r in targets(a.which).items() if t not in routes]
    print(f"{a.arm} {a.which}: {len(todo)} targets to route", file=sys.stderr)
    mini = os.path.join(SWE, a.arm, "served-repaired")
    for i, (t, r) in enumerate(todo):
        t0 = time.time()
        q = AR.question(r)
        got, rep = ask(a.url, q, a.serve_log)
        text = text_of(got)
        with open(os.path.join(served, f"{t}.md"), "w") as f:
            f.write(text)
        rec = {"situation": got.get("situation") if got.get("advice") else None,
               "ms": round(1000 * (time.time() - t0)), "question_sha256": hashlib.sha256(q.encode()).hexdigest()}
        if rep:
            rec["router_named"] = rep["named"]
            rec["repaired_to"] = rep["key"]
            with open(os.path.join(out, "logs", f"router-repairs-{a.which}.jsonl"), "a") as f:
                f.write(json.dumps({"task": t, **rep}) + "\n")
        if a.which == "lite":
            was = open(os.path.join(mini, f"{t}.md")).read()
            rec["mini_situation"] = situation(was)
            rec["same_situation"] = rec["situation"] == rec["mini_situation"]
            rec["same_text"] = text == was
        routes[t] = rec
        summary = {"arm": a.arm, "set": a.which, "routed": len(routes),
                   "no_advice": sum(1 for v in routes.values() if not v["situation"]),
                   "repaired": sum(1 for v in routes.values() if v.get("repaired_to")),
                   "unmatched_names": sum(1 for v in routes.values() if "router_named" in v and not v["repaired_to"])}
        if a.which == "lite":
            summary["same_situation_as_mini"] = sum(1 for v in routes.values() if v["same_situation"])
            summary["same_text_as_mini"] = sum(1 for v in routes.values() if v["same_text"])
        with open(idx, "w") as f:
            json.dump({**summary, "tasks": routes}, f, indent=1, sort_keys=True)
            f.write("\n")
        if (i + 1) % 25 == 0:
            print(f"  {i + 1}/{len(todo)} {json.dumps(summary)}", file=sys.stderr)
    print(json.dumps(summary if routes else {}), file=sys.stderr)


if __name__ == "__main__":
    sys.exit(main())
