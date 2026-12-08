#!/usr/bin/env python3
"""ORCA's no-goal day-1 and day-2 note checkpoints (ampup-curve-1) served on the whole benchmark.

ampup-curve-1 learned the no-goal notes one learn day at a time and routed only the 132 mini tasks at each
checkpoint. The full run (2026-10-22-full-orca-arms) scores 293 tasks. Here the day-1 and day-2 checkpoint stores are
restored from their archives, exactly as ampup-curve-1 left them, and route the other 161 tasks (the 121 Hard tasks
and the 40 controls) the way curve.py routed the mini's: POST /advice with the task's question, Haiku 5.5 through
OpenRouter, MEMSTORE_ADVICE_EVIDENCE=0, the router's shortened keys repaired. Nothing is learned again.

For one (day, fold):
1. **restore** `nogoal-fold<k>-day<i>.tgz` (curve.py's local archive, or `$EVALS_DURABLE_URL/ampup-curve-1/`), its
   sha256 checked against ampup-curve-1's `nogoal/logs/archives.txt`, at its recorded path;
2. **check** the restored store is the checkpoint: its exported map, index and notes are byte for byte
   ampup-curve-1's `nogoal/day<i>/learned/fold<k>/`;
3. **route** the fold's non-mini tasks (split/folds.json: each task's advice fold, whose days don't hold the task's
   day) to `nogoal/day<i>/served/<task>.md`, `routes-fold<k>.json`.

    python3 full.py route <1|2> <1|2> --port 9703 --meter 9713
    python3 full.py notes     # 293 files a day: the mini's 132 notes as pinned, the 161 new ones cut to the note
    python3 full.py arms      # evals/arms/orca-bench/ampup-nogoal-notes-day<i>-full.yaml
"""
import argparse
import filecmp
import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
CURVE = os.path.join(ROOT, "orca-bench", "runs", "ampup-curve-1")
spec = importlib.util.spec_from_file_location("curve", os.path.join(CURVE, "curve.py"))
C = importlib.util.module_from_spec(spec)
spec.loader.exec_module(C)
RR = C.RR

GOAL = "nogoal"
DAYS = (1, 2)
# Where the checkpoint archives are kept beyond curve.py's local copies (a bucket URL); unset: local archives only.
GCS = os.environ["EVALS_DURABLE_URL"].rstrip("/") + "/ampup-curve-1" if os.environ.get("EVALS_DURABLE_URL") else None
SC = os.path.join(C.BENCH_HOME, "sc")   # the archives' recorded parent: a link to the scratch stores, as curve.py's README sets
ARCH = os.path.join(C.SCRATCH, "archives")
ALL = os.path.join(ROOT, "orca-bench", "runs", "memory-arms-1", "subset_ids.txt")
ROUTE_PROJECTION = 0.6   # a checkpoint's routing of about 80 tasks (Haiku; the mini's 63-69 cost $0.11 or less)


def ids(path):
    return [l.strip() for l in open(path) if l.strip() and not l.startswith("#")]


def extra_ids(k):
    """The fold's tasks of the full set that the mini doesn't hold: the ones ampup-curve-1 never routed."""
    folds = json.load(open(os.path.join(C.base_dir(GOAL), "split", "folds.json")))
    mini = set(ids(C.MINI))
    return [t for t in ids(ALL) if t not in mini and folds[t] == k]


def sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def restore(i, k):
    name = f"{GOAL}-fold{k}-day{i}.tgz"
    want = {os.path.basename(p): h for h, p in (l.split() for l in open(os.path.join(CURVE, GOAL, "logs",
                                                                                     "archives.txt")))}[name]
    tgz = os.path.join(ARCH, name)
    os.makedirs(ARCH, exist_ok=True)
    if not os.path.exists(tgz) or sha(tgz) != want:
        if not GCS:
            raise SystemExit(f"{tgz}: missing (run curve.py for this checkpoint, or set EVALS_DURABLE_URL)")
        subprocess.run(["gcloud", "storage", "cp", f"{GCS}/{name}", tgz + ".part"], check=True)
        os.rename(tgz + ".part", tgz)
    if sha(tgz) != want:
        raise SystemExit(f"{name}: sha256 isn't the recorded {want}")
    top = subprocess.run(["tar", "-tzf", tgz], capture_output=True, text=True, check=True).stdout.split("\n")[0]
    store = os.path.join(SC, top.strip("/").split("/")[0])
    if not os.path.islink(SC):
        os.makedirs(os.path.join(C.SCRATCH, "stores"), exist_ok=True)
        os.symlink(os.path.join(C.SCRATCH, "stores"), SC)
    shutil.rmtree(os.path.realpath(store), ignore_errors=True)
    subprocess.run(["tar", "-C", SC, "-xzf", tgz], check=True)
    return store


def route(a):
    i, k = a.day, a.fold
    tag = f"{GOAL} day {i} fold {k}"
    here = os.path.join(HERE, GOAL)
    logs = os.path.join(here, "logs")
    ddir = os.path.join(here, f"day{i}")
    os.makedirs(logs, exist_ok=True)
    os.makedirs(os.path.join(ddir, "served"), exist_ok=True)
    base = C.load(GOAL)
    days = C.fold_days(GOAL, k)
    todo = extra_ids(k)
    for t in todo:   # the folds: the store that routes a task learned from no run of its day
        if C.task_day(t) in days:
            raise SystemExit(f"{t}: its day {C.task_day(t)} is one fold {k} learned from")

    store = restore(i, k)
    print(f"{tag}: restored {store}; route {len(todo)} tasks", flush=True)
    url = f"http://127.0.0.1:{a.port}"
    rlog = os.path.join(logs, f"usage-route-fold{k}-day{i}.jsonl")
    if os.path.exists(rlog):
        os.rename(rlog, rlog + f".aborted-{int(time.time())}")
    C.budget(ROUTE_PROJECTION, f"{tag} route")
    mp = C.meter(a.meter, rlog)
    slog = os.path.join(logs, f"serve-fold{k}-day{i}-route.log")
    srv = C.serve(store, a.port, slog, MEMSTORE_ADVICE_EVIDENCE="0", MEMSTORE_ADVICE_ROUTE="openrouter",
                  MEMSTORE_ADVICE_ROUTE_MODEL=C.HAIKU, MEMSTORE_ADVICE_ROUTE_KEY_FILE=C.KEY,
                  MEMSTORE_ADVICE_ROUTE_URL=f"http://127.0.0.1:{a.meter}/api/v1")
    try:
        # 2. the restored store is the checkpoint ampup-curve-1 served
        was = os.path.join(CURVE, GOAL, f"day{i}", "learned", f"fold{k}")
        with tempfile.TemporaryDirectory() as tmp:
            C.export(url, tmp)
            got, want = sorted(os.listdir(tmp)), sorted(f for f in os.listdir(was))
            if got != want or any(not filecmp.cmp(os.path.join(tmp, f), os.path.join(was, f), shallow=False)
                                  for f in got):
                raise SystemExit(f"{tag}: the restored store's map/notes aren't ampup-curve-1's {was}")
        print(f"{tag}: map, index and {len(got) - 2} notes match ampup-curve-1's checkpoint", flush=True)

        # 3. route, as curve.py run routed the mini tasks
        rpath = os.path.join(ddir, f"routes-fold{k}.json")
        routes = json.load(open(rpath)) if os.path.exists(rpath) else {}
        for t in todo:
            if t in routes and os.path.exists(os.path.join(ddir, "served", f"{t}.md")):
                continue
            at = os.path.getsize(slog)
            t0 = time.time()
            got = C.post(url, "/advice", {"question": base.question(C.TASKS, t)})
            ms = round(1000 * (time.time() - t0))
            said, fixed = None, None
            if not got.get("advice"):
                said = RR.named_since(slog, at)
                if said is not None:
                    fixed = RR.repair(RR.Memstore(url), said)
                    with open(os.path.join(logs, "router-repairs.jsonl"), "a") as f:
                        f.write(json.dumps({"fold": k, "day": i, "task": t, "named": said,
                                            "key": fixed[0] if fixed else None}) + "\n")
                    if fixed:
                        got = {"situation": fixed[0], "advice": fixed[1]}
            text = f"Situation: `{got['situation']}`\n\n{got['advice']}" if got.get("advice") else C.NO_ADVICE
            with open(os.path.join(ddir, "served", f"{t}.md"), "w") as f:
                f.write(text.rstrip() + "\n")
            routes[t] = {"fold": k, "situation": got.get("situation"), "ms": ms,
                         **({"repaired_from": said} if fixed else {}),
                         **({"unmatched": said} if said and not fixed else {})}
            with open(rpath, "w") as f:
                json.dump(routes, f, indent=0, sort_keys=True)
                f.write("\n")
    finally:
        srv.stop()
        mp.stop()
    spent, _ = C.usage(rlog)
    print(f"{tag}: routed {len(routes)} (${spent['cost']:.2f}, {spent['failed']} failed calls)", flush=True)


def notes(a):
    """Each day's 293 files: the mini's 132 notes byte for byte as ampup-curve-1 pinned them, and the 161 new
    answers cut to the note alone (ampup-split-1/split.py) with any of the task's own answer times masked
    (curve.py mask), as curve.py notes does."""
    spec = importlib.util.spec_from_file_location("ampup_split", os.path.join(ROOT, "orca-bench", "runs",
                                                                              "ampup-split-1", "split.py"))
    sp = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(sp)
    ls = C._leak_scan()
    masked = []
    for i in DAYS:
        mini = os.path.join(CURVE, GOAL, f"day{i}", "notes")
        src = os.path.join(HERE, GOAL, f"day{i}", "served")
        out = os.path.join(HERE, GOAL, f"day{i}", "notes")
        os.makedirs(out, exist_ok=True)
        new = sorted(f for f in os.listdir(src) if f.endswith(".md"))
        old = sorted(f for f in os.listdir(mini) if f.endswith(".md"))
        if set(new) & set(old) or len(new) + len(old) != len(ids(ALL)):
            raise SystemExit(f"day {i}: {len(old)} mini + {len(new)} new files aren't the {len(ids(ALL))} tasks")
        for n in set(os.listdir(out)) - set(new) - set(old):
            os.remove(os.path.join(out, n))
        for n in old:
            shutil.copyfile(os.path.join(mini, n), os.path.join(out, n))
        none = sum(open(os.path.join(mini, n)).read() == C.NO_ADVICE + "\n" for n in old)
        for n in new:
            note, _, _ = sp.split(open(os.path.join(src, n)).read())
            none += note == sp.NO_ADVICE
            note, hits = C.mask(note, ls.orca_strings(C.TASKS, n[:-3]))
            if hits:
                masked.append({"day": i, "task": n[:-3], "masked": hits})
            with open(os.path.join(out, n), "w") as f:
                f.write(note)
        print(json.dumps({"day": i, "files": len(new) + len(old), "mini": len(old), "new": len(new),
                          "no_advice": none, "masked_files": sum(m["day"] == i for m in masked)}))
    with open(os.path.join(HERE, GOAL, "logs", "masked.json"), "w") as f:
        json.dump(masked, f, indent=1)
        f.write("\n")


PORTS = {1: 8788, 2: 8789}   # each ORCA gateway has a port of its own (8766-8787 are taken)
WHEN = {1: "the first learn day", 2: "the first two learn days"}


def arms(a):
    """evals/arms/orca-bench/ampup-nogoal-notes-day<i>-full.yaml: ampup-nogoal-notes-day<i> with its advice folder
    (the same 132 mini notes, plus the other 161 tasks routed on the same checkpoint), pin, port and tools changed."""
    sys.path.insert(0, ROOT)
    from evals import specs
    for i, port in PORTS.items():
        was, name = f"ampup-{GOAL}-notes-day{i}", f"ampup-{GOAL}-notes-day{i}-full"
        rel = os.path.relpath(os.path.join(HERE, GOAL, f"day{i}", "notes"), ROOT)
        files = [f for f in os.listdir(os.path.join(ROOT, rel)) if f.endswith(".md")]
        none = sum(open(os.path.join(ROOT, rel, f)).read() == C.NO_ADVICE + "\n" for f in files)
        h = specs.content_hash(rel)
        desc = (f"{was} on the whole benchmark: the same checkpoint (memstore d449757's no-goal notes after "
                f"{WHEN[i]} of each fold's practice runs, orca-bench/runs/ampup-curve-1), the same passage search and "
                f"notes-only rule. Its 132 mini tasks get {was}'s files byte for byte; the other 161 (the Hard tasks "
                f"and the controls) were routed on the restored checkpoint store the same way "
                f"(orca-bench/runs/ampup-curve-full-1/full.py). A task routed to a situation with no note, or to a "
                f"procedure, gets no advice.")
        out, skip = [], False
        for ln in open(os.path.join(ROOT, "evals", "arms", "orca-bench", f"{was}.yaml")).read().split("\n"):
            if ln.startswith("name: "):
                out.append(f"name: {name}")
            elif ln.startswith("description: >"):
                out.append("description: >")
                cur = "  "
                for w in desc.split(" "):
                    if len(cur) + len(w) + 1 > 118:
                        out.append(cur.rstrip())
                        cur = "  "
                    cur += w + " "
                out.append(cur.rstrip())
                skip = True
            elif skip and ln.startswith("  "):
                continue
            else:
                skip = False
                if ln.startswith("  port: "):
                    ln = ln.replace(f"port: {C.PORTS[(GOAL, i)]}", f"port: {port}")
                elif ln.startswith("  bin: "):
                    ln = f"  bin: {os.path.relpath(os.path.join(HERE, 'kb', 'bin-' + name), ROOT)}"
                elif ln.startswith("  path: "):
                    ln = f"  path: {rel}"
                elif ln.startswith("  sha256: "):
                    ln = f"  sha256: {h}   # {len(files)} files, all 293 tasks; {none} get no advice"
                out.append(ln)
        with open(os.path.join(ROOT, "evals", "arms", "orca-bench", f"{name}.yaml"), "w") as f:
            f.write("\n".join(out))
        # the gateway's tools: the checkpoint arm's, with this arm's name and port
        src = os.path.join(CURVE, "kb", f"bin-{was}")
        dst = os.path.join(HERE, "kb", f"bin-{name}")
        os.makedirs(dst, exist_ok=True)
        for t in os.listdir(src):
            text = open(os.path.join(src, t)).read()
            text = text.replace(f"Arm: {was} ", f"Arm: {name} ").replace(f"kb.internal:{C.PORTS[(GOAL, i)]}/",
                                                                          f"kb.internal:{port}/")
            text = text.replace(f"learned from {'the first learn day' if i == 1 else 'the first two learn days'})",
                                f"learned from {WHEN[i]}, served on all 293 tasks)")
            with open(os.path.join(dst, t), "w") as f:
                f.write(text)
            os.chmod(os.path.join(dst, t), 0o755)
        print(json.dumps({"arm": name, "advice": rel, "sha256": h, "files": len(files), "no_advice": none}))


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("route")
    r.add_argument("day", type=int, choices=DAYS)
    r.add_argument("fold", type=int, choices=(1, 2))
    r.add_argument("--port", type=int, required=True)
    r.add_argument("--meter", type=int, required=True)
    sub.add_parser("notes")
    sub.add_parser("arms")
    a = ap.parse_args()
    {"route": route, "notes": notes, "arms": arms}[a.cmd](a)


if __name__ == "__main__":
    main()
