#!/usr/bin/env python3
"""How long the memstore gateway's passages-mode answers are, against the openviking arm's, on the agents' own queries.

    MEMSTORE_BIN=<memstore d449757> python3 orca-bench/runs/ampup-split-1/measure_budget.py [--port 9301] \
        [--caps 240-300] > orca-bench/runs/ampup-split-1/logs/search-budget.json

Reads every kb_search the agents made through the openviking gateway in the ORCA minis that ran that arm (its
request logs, results/orca-bench/<session>/kb/openviking-*.jsonl, which record each answer's bytes), serves the
orca-bench/memstore store here (`memstore serve org --local`, models off), and answers each query with the gateway's
passages mode at each per-passage cap in --caps. Picks the cap whose mean answer length is nearest the openviking
arm's, and checks that raw mode answers every query exactly as the gateway before passages mode did (`--orig`, the
file at 96c11204a). No model call: the store embeds queries locally (bge-small).
"""
import argparse
import glob
import importlib.util
import json
import os
import statistics as st
import subprocess
import sys
import types

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
sys.path.insert(0, ROOT)
from evals import builds  # noqa: E402
from evals.builds import memstore  # noqa: E402

GATEWAY = os.path.join(ROOT, "orca-bench/runs/memstore-arm-1/kb/kb_proxy_memstore.py")
SESSIONS = ("2026-10-20-mini-orca-apples", "2026-10-20-mini-orca-goal")
RANKING = '{"recency": false, "diverse": false}'


def load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def logged():
    """[(session, query, bytes)] for every kb_search an agent made through the openviking gateway (not the probes)."""
    out = []
    for s in SESSIONS:
        for f in sorted(glob.glob(os.path.join(ROOT, "results/orca-bench", s, "kb", "openviking-*.jsonl"))):
            for line in open(f):
                try:
                    r = json.loads(line)
                except ValueError:   # a line cut off when the VM was deleted
                    continue
                if r["route"] == "/search" and r["status"] == 200 and r["client"] != "127.0.0.1":
                    out.append((s, r["q"], r["bytes"]))
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=9301)
    ap.add_argument("--caps", default="240-300")
    ap.add_argument("--orig", help="the gateway before passages mode (git show 96c11204a:<gateway>)")
    a = ap.parse_args()
    lo, hi = map(int, a.caps.split("-"))
    s = builds.spec("orca-bench/memstore")
    m = builds.built(s)
    srv = memstore.LocalServer(s, m["store"]["path"], "org", a.port, "bench")
    try:
        cache = {}

        def ms(route, *args):
            k = json.dumps([route, args], sort_keys=True)
            if k not in cache:
                body = json.dumps({"data": [[0, *args]]}).encode()
                import urllib.request
                req = urllib.request.Request(srv.url + route, data=body, method="POST",
                                             headers={"Content-Type": "application/json"})
                with urllib.request.urlopen(req, timeout=120) as r:
                    cache[k] = json.load(r)["data"][0][1]
            return cache[k]

        eps = os.path.join(m["store"]["path"], m["store"]["corpus"]["orca-raw"])
        source = {}
        for line in open(eps):
            e = json.loads(line)
            source[e["episode_id"]] = e["source"]

        def gateway(path, mode, name):
            gw = load(path, name)
            gw.A = types.SimpleNamespace(mode=mode, memstore=srv.url, ranking=RANKING)
            gw.SOURCE, gw.ms = source, ms
            return gw

        rows = logged()
        ov = [b for _, _, b in rows]
        gw = gateway(GATEWAY, "passages", "gw_passages")
        by_cap = {}
        for c in range(lo, hi + 1):
            gw.PASSAGE_CHARS = c
            got = [len(gw.search(q)[0].encode()) for _, q, _ in rows]
            by_cap[c] = {"mean": round(st.mean(got), 1), "median": st.median(got)}
        best = min(by_cap, key=lambda c: (abs(by_cap[c]["mean"] - st.mean(ov)), c))
        gw.PASSAGE_CHARS = best
        per_session = {}
        hits = []
        for sess, q, b in rows:
            text, n = gw.search(q)
            hits.append(n)
            per_session.setdefault(sess, {"openviking": [], "passages": []})
            per_session[sess]["openviking"].append(b)
            per_session[sess]["passages"].append(len(text.encode()))
        out = {"queries": len(rows), "distinct": len({q for _, q, _ in rows}), "sessions": list(SESSIONS),
               "openviking": {"mean": round(st.mean(ov), 1), "median": st.median(ov), "min": min(ov), "max": max(ov)},
               "passages_hits_mean": st.mean(hits), "cap_chosen": best, "cap_in_gateway": load(GATEWAY, "g2").PASSAGE_CHARS,
               "at_cap": by_cap[best], "by_cap": by_cap,
               "per_session": {k: {kk: round(st.mean(v), 1) for kk, v in d.items()} for k, d in per_session.items()}}
        if a.orig:
            old, new = gateway(a.orig, "raw", "gw_old"), gateway(GATEWAY, "raw", "gw_new")
            same = sum(old.search(q) == new.search(q) for _, q, _ in rows)
            raw = [len(new.search(q)[0].encode()) for _, q, _ in rows]
            out["raw_mode"] = {"unchanged": f"{same} of {len(rows)}", "mean": round(st.mean(raw), 1)}
        print(json.dumps(out, indent=1))
    finally:
        srv.close()


if __name__ == "__main__":
    main()
