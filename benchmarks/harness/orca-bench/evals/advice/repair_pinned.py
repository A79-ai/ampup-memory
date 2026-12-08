#!/usr/bin/env python3
"""The table's pinned AmpUp arms with the router's shortened keys repaired: `served-repaired/` beside `served/`.

memstore d449757 drops a task when its router names a key by its last part alone (route_repair.py). Each arm's routing
log (`logs/serve-fold<k>-2.log`, the server that routed the fold) says what the router named, one request after
another in the order `advice_runs.py route` asked them; `routes-fold<k>.json` holds the same requests' times, which
pin each request to its task. For each such task this renders, from the fold's own store (the archive taken after
it routed, served with no model), what memstore would have served had it read the name: the one key whose last part
it is, through route_repair.py (no model call). A name that matches no key, or more than one, stays no advice, as
does a "no line fits". Every other file is copied unchanged, and checked: each key it serves is rendered again from
the same store and must equal it byte for byte (a file a leak scan edited after routing differs, and is listed).

    python3 evals/advice/repair_pinned.py misses <arm dir>                      # the router's misses, by fold
    python3 evals/advice/repair_pinned.py fold <arm dir> <fold> --url <the fold's store, served>
    python3 evals/advice/repair_pinned.py finish <arm dir> [--orca-tasks <dir>] [--swe-cases <dir>]
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import exp_runs as X  # noqa: E402
import route_repair as RR  # noqa: E402

ROOT = X.ROOT
MINI = {"tau2": "evals/splits/tau2-banking/mini.txt", "orca": "evals/splits/orca-bench/mini.txt",
        "lme": "evals/splits/longmemeval/mini.txt", "swe": None}   # SWE: the Lite mini is every routed target
REQUEST = re.compile(r"^slow request: /advice 200 in (\d+) ms\s*$")


def bench(arm):
    for key, b in (("tau2-banking", "tau2"), ("orca-bench", "orca"), ("swe-context-bench", "swe"),
                   ("longmemeval", "lme")):
        if key in os.path.abspath(arm):
            return b
    raise SystemExit(f"{arm}: not a τ², ORCA, SWE or LongMemEval arm folder")


def module(arm):
    path, _ = X.module_of(os.path.abspath(arm))
    return X.load(path, "pinned_" + re.sub(r"\W", "_", os.path.abspath(arm)))


def order(arm, fold, m=None):
    """The tasks `advice_runs.py route <fold>` asked, in its order."""
    m = m or module(arm)
    b = bench(arm)
    if b == "tau2":
        return list(m.folds()[fold])
    if b == "orca":
        return m._ids(f"fold{fold}_score.txt")
    if b == "lme":
        return list(m.folds()[1])
    return sorted(r["instance_id"] for r in m._jsonl(m.LITE))


def folds(arm):
    return sorted(int(f[len("routes-fold"):-5]) for f in os.listdir(arm) if re.match(r"routes-fold\d+\.json$", f))


def requests(log):
    """Each /advice request in the log, in order: what the router named that no key matched, or "none", or None."""
    out, said = [], None
    for line in open(log, errors="replace"):
        line = line.rstrip("\n")
        m = RR.NAMED.match(line)
        if m:
            try:
                said = json.loads(m.group(1))
            except ValueError:
                said = m.group(1)[1:-1]
            continue
        if line.startswith("advice: no line of ") and line.endswith("fits the question"):
            said = "none"
            continue
        m = REQUEST.match(line)
        if m:
            out.append({"named": said, "ms": int(m.group(1))})
            said = None
    return out


def misses(arm, fold, m=None):
    """{"tasks": the route order, "misses": [(task, name)], "none": [task]} for one fold, each request matched to its
    task by order and checked by its time."""
    arm = os.path.abspath(arm)
    tasks = order(arm, fold, m)
    routes = json.load(open(os.path.join(arm, f"routes-fold{fold}.json")))
    reqs = requests(os.path.join(arm, "logs", f"serve-fold{fold}-2.log"))
    named = [r for r in reqs if r["named"] is not None]
    if len(reqs) != len(tasks):
        if named:
            raise SystemExit(f"{arm} fold {fold}: {len(reqs)} requests logged for {len(tasks)} tasks")
        return {"tasks": tasks, "misses": [], "none": [], "checked": 0}
    for i, (t, r) in enumerate(zip(tasks, reqs)):
        d = routes[t]["ms"] - r["ms"]
        if not 0 <= d <= (10_000 if i == 0 else 2000):   # the first request may wait on the server's warm-up
            raise SystemExit(f"{arm} fold {fold}: {t}'s request took {routes[t]['ms']} ms, the log's {r['ms']} ms")
        if r["named"] is not None and routes[t]["situation"] is not None:
            raise SystemExit(f"{arm} fold {fold}: {t} was routed to {routes[t]['situation']}, yet the router missed")
    return {"tasks": tasks, "checked": len(tasks),
            "misses": [(t, r["named"]) for t, r in zip(tasks, reqs) if r["named"] not in (None, "none")],
            "none": [t for t, r in zip(tasks, reqs) if r["named"] == "none"]}


def cmd_misses(a):
    m = module(a.arm)
    out = {}
    for k in folds(a.arm):
        got = misses(a.arm, k, m)
        out[f"fold{k}"] = {"routed": len(got["tasks"]), "checked by time": got["checked"],
                           "shortened": [{"task": t, "named": n} for t, n in got["misses"]], "no line fits": got["none"]}
    print(json.dumps(out, indent=1, ensure_ascii=False))
    return out


def cmd_fold(a):
    arm, k = os.path.abspath(a.arm), a.fold
    served, out = os.path.join(arm, "served"), os.path.join(arm, "served-repaired")
    if not os.path.isdir(out):
        shutil.copytree(served, out)
    got = misses(arm, k)
    ms = RR.Memstore(a.url)
    cands = {c[0]: c for c in RR.candidates(ms)}
    same, differ = [], []
    for t in got["tasks"]:
        text = open(os.path.join(served, f"{t}.md")).read()
        m = re.match(r"^Situation: `([^`]+)`\n\n", text)
        if not m:
            continue
        mine = f"Situation: `{m.group(1)}`\n\n{RR.render(ms, cands[m.group(1)])}".rstrip() + "\n" \
            if m.group(1) in cands else None
        (same if mine == text else differ).append(t)
    repaired, unmatched = [], []
    for t, named in got["misses"]:
        key = RR.match(named, list(cands))
        text = RR.render(ms, cands[key]) if key else None
        if not text:
            unmatched.append({"task": t, "named": named})
            continue
        with open(os.path.join(out, f"{t}.md"), "w") as f:
            f.write(f"Situation: `{key}`\n\n{text}".rstrip() + "\n")
        repaired.append({"task": t, "named": named, "key": key})
    log = os.path.join(arm, "route-repair.json")
    rec = json.load(open(log)) if os.path.exists(log) else {}
    rec[f"fold{k}"] = {"routed": len(got["tasks"]), "verified": len(same), "differ": differ, "repaired": repaired,
                       "unmatched": unmatched, "no line fits": got["none"]}
    with open(log, "w") as f:
        json.dump(rec, f, indent=1, ensure_ascii=False, sort_keys=True)
        f.write("\n")
    print(json.dumps(rec[f"fold{k}"], ensure_ascii=False))
    return rec[f"fold{k}"]


def _sha(path):
    from evals import specs
    return specs.content_hash(os.path.relpath(path, ROOT))


def leak_scan(arm, changed, a):
    """The bench's own leak scan, on the changed files alone: {task: hits}."""
    b = bench(arm)
    out = os.path.join(arm, "served-repaired")
    if not changed:
        return {}
    if b == "lme":
        m = module(arm)
        return {t: h for t in changed if (h := m.leaks(t, open(os.path.join(out, f"{t}.md")).read()))}
    with tempfile.TemporaryDirectory() as tmp:
        d = os.path.join(tmp, "served")
        os.makedirs(d)
        for t in changed:
            shutil.copy(os.path.join(out, f"{t}.md"), d)
        if b == "swe":
            if not a.swe_cases:
                raise SystemExit("finish needs --swe-cases for SWE's leak scan")
            subprocess.run([sys.executable, os.path.join(HERE, "swe-context-bench", "leak_scan.py"), d,
                            "--cases", a.swe_cases], capture_output=True, text=True)
            got = json.load(open(os.path.join(tmp, "leak-scan.json")))
            if got.get("files") != len(changed):
                raise SystemExit(f"SWE's leak scan read {got.get('files')} files of {len(changed)}")
            return got.get("hits") or {}
        cmd = [sys.executable, os.path.join(HERE, "leak_scan.py"), b, d]
        if b == "orca":
            if not a.orca_tasks:
                raise SystemExit("finish needs --orca-tasks for ORCA's leak scan")
            cmd += ["--tasks-dir", a.orca_tasks]
        p = subprocess.run(cmd, capture_output=True, text=True)
        if p.returncode not in (0, 1):
            raise SystemExit(p.stderr)
        hits = {}
        for line in p.stdout.splitlines():
            m = re.match(r"^HIT (\S+): (.*)$", line)
            if m and m.group(1) in changed:
                hits.setdefault(m.group(1), []).append(m.group(2))
        if p.returncode == 1 and not hits:
            raise SystemExit(f"the leak scan found hits it didn't name in a form read here:\n{p.stdout}")
        return hits


def cmd_finish(a):
    arm = os.path.abspath(a.arm)
    served, out = os.path.join(arm, "served"), os.path.join(arm, "served-repaired")
    rec = json.load(open(os.path.join(arm, "route-repair.json")))
    if sorted(rec) != [f"fold{k}" for k in folds(arm)]:
        raise SystemExit(f"{arm}: folds repaired {sorted(rec)}, routed {folds(arm)}")
    names = sorted(os.listdir(served))
    if names != sorted(os.listdir(out)):
        raise SystemExit("served-repaired holds other files than served")
    changed = [n[:-3] for n in names if open(os.path.join(served, n)).read() != open(os.path.join(out, n)).read()]
    b = bench(arm)
    mini = set(open(os.path.join(ROOT, MINI[b])).read().split()) if MINI[b] else None
    by_task = {r["task"]: {**r, "fold": int(f[4:])} for f, v in rec.items() for r in v["repaired"]}
    if set(changed) != set(by_task):
        raise SystemExit(f"changed {sorted(set(changed) ^ set(by_task))} without a repair, or a repair unchanged")
    hits = leak_scan(arm, changed, a)
    doc = {
        "arm": X._rel(arm),
        "pinned": {"path": X._rel(served), "sha256": _sha(served)},
        "repaired": {"path": X._rel(out), "sha256": _sha(out)},
        "mini": MINI[b] or "every routed target (Lite)",
        "changed": [{**by_task[t], "in_mini": mini is None or t in mini} for t in sorted(changed)],
        "changed_in_mini": sorted(t for t in changed if mini is None or t in mini),
        "unmatched": sorted((r for v in rec.values() for r in v["unmatched"]), key=lambda r: r["task"]),
        "no_line_fits": sorted(t for v in rec.values() for t in v["no line fits"]),
        "verified_unchanged": sum(v["verified"] for v in rec.values()),
        "differ_from_render": sorted(t for v in rec.values() for t in v["differ"]),
        "leak_scan_of_changed": {"files": len(changed), "hits": hits},
        "how": "evals/advice/repair_pinned.py (route_repair.py on the fold archives, served with no model)",
    }
    with open(os.path.join(arm, "changed.json"), "w") as f:
        json.dump(doc, f, indent=1, ensure_ascii=False)
        f.write("\n")
    print(json.dumps({k: doc[k] for k in ("arm", "repaired", "changed_in_mini", "unmatched", "differ_from_render",
                                          "leak_scan_of_changed")}, ensure_ascii=False, indent=1))
    return doc


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("misses")
    s.add_argument("arm")
    s = sub.add_parser("fold")
    s.add_argument("arm")
    s.add_argument("fold", type=int)
    s.add_argument("--url", required=True)
    s = sub.add_parser("finish")
    s.add_argument("arm")
    s.add_argument("--orca-tasks")
    s.add_argument("--swe-cases")
    a = ap.parse_args(argv)
    {"misses": cmd_misses, "fold": cmd_fold, "finish": cmd_finish}[a.cmd](a)


if __name__ == "__main__":
    main()
