"""DolphinBench's advice climb: a train/validation/test split, advice learned on train, versions kept on validation.

    python3 -m evals.adapters.dolphinbench.climb split [--check]   # evals/splits/dolphinbench/climb.json, climb-*.txt
    python3 -m evals.adapters.dolphinbench.climb folds             # the split as advice.py's folds (train 1, rest 2)

- **The split.** Per persona, tests joined when they share a load-bearing fact or a message one rests on (as
  advice.py's folds join them) are one group; the groups are shuffled with a fixed seed and dealt to train,
  validation and test until each holds its share (10%, 10%, 80%); a group too big for train or validation goes
  to test. So no fact or source message is in two parts, and
  advice learned from a train run's reason (which names what its checks expected) can't carry a validation or test
  answer.
- **Advice.** advice.py serves each test the note learned from the other fold's runs. Written as folds, train is
  fold 1 and validation and test are fold 2, so validation and test get advice learned from train runs only
  (`folds` writes evals/splits/dolphinbench/climb-folds.json for advice.py's DOLPHINBENCH_FOLDS).
- **The climb.** Each version runs on train and validation in sessions of its own (a session's arms are fixed), and
  is kept only if it beats the best version's validation score; the best runs once on test with files and memstore.
"""
import argparse
import json
import os
import random
import time
import urllib.error

from evals import results as R
from evals.adapters import dolphinbench as D
from evals.adapters.dolphinbench import advice as A

SPLITS = os.path.join(R.ROOT, "evals", "splits", "dolphinbench")
SHARES = {"train": 0.1, "val": 0.1, "test": 0.8}
SEED = 20261022


def groups(persona):
    """The persona's tests, grouped: two tests that share a load-bearing fact or a source message are one group."""
    src = A._facts(persona)
    parent = {n: n for n in range(1, 201)}

    def find(x):
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        return x
    owner = {}
    for n in range(1, 201):
        for f in A._load_bearing(persona, n):
            for key in [("fact", f), *(("message", s) for s in src.get(f, ()))]:
                if key in owner:
                    parent[find(n)] = find(owner[key])
                else:
                    owner[key] = n
    out = {}
    for n in range(1, 201):
        out.setdefault(find(n), []).append(n)
    return sorted(out.values(), key=lambda g: g[0])


def split():
    """{task: train|val|test}: per persona, the shuffled groups dealt to the part furthest below its share."""
    out = {}
    for p in D.PERSONAS:
        gs = groups(p)
        random.Random(f"{SEED}-{p}").shuffle(gs)
        want = {k: v * 200 for k, v in SHARES.items()}
        have = {k: 0 for k in SHARES}
        for g in gs:
            # A group goes to train or validation only if it fits in that part's share; a big one goes to test.
            fits = [s for s in SHARES if s == "test" or have[s] + len(g) <= want[s]]
            k = max(fits, key=lambda s: (want[s] - have[s]) / want[s])
            have[k] += len(g)
            for n in g:
                out[D.task_id(p, n)] = k
    return out


def check(s):
    """Problems: a fact or a source message in two parts of a persona."""
    bad = []
    for p in D.PERSONAS:
        src, seen = A._facts(p), {}
        for n in range(1, 201):
            part = s[D.task_id(p, n)]
            for f in A._load_bearing(p, n):
                for key in [("fact", f), *(("message", m) for m in src.get(f, ()))]:
                    if seen.setdefault(key, part) != part:
                        bad.append(f"{p}: {key[0]} {key[1]} is in {seen[key]} and {part}")
    return bad


def pooled(out, sources, tasks):
    """Advice learned from every persona's train runs in one store (`sources`: advice folders whose runs/ were written
    by advice.py `runs`), then routed to `tasks` (validation or test only). With 20 runs a persona, most situations
    had one wrong run and memstore writes a note only for two or more (round 1: 4 notes); pooled, a situation
    common to the personas has more."""
    import subprocess
    store = os.path.join(out, "stores", "pooled")
    os.makedirs(store, exist_ok=True)
    runs = []
    for src in sources:
        for p in D.PERSONAS:
            path = os.path.join(src, "runs", f"{p}-f1.jsonl")
            if os.path.exists(path):
                runs += [json.loads(l) for l in open(path)]
    if any(split()[r["practice"]] != "train" for r in runs):
        raise SystemExit("a practice run outside train")
    os.makedirs(os.path.join(out, "runs"), exist_ok=True)
    with open(os.path.join(out, "runs", "pooled.jsonl"), "w") as f:
        f.writelines(json.dumps(r, ensure_ascii=False) + "\n" for r in runs)
    load = os.path.join(out, "stores", "pooled.load.jsonl")
    with open(load, "w") as f:
        f.writelines(json.dumps({k: v for k, v in r.items() if k != "practice"}, ensure_ascii=False) + "\n" for r in runs)
    b = A._bin()
    if not os.path.exists(os.path.join(store, ".loaded")):
        r = subprocess.run([b, "runs", "load", "org", load, "--local", store], capture_output=True, text=True, env=A._env())
        if r.returncode:
            raise SystemExit(f"runs load failed: {(r.stderr or r.stdout)[-600:]}")
        open(os.path.join(store, ".loaded"), "w").write(r.stdout)
    r = subprocess.run([b, "advice", "org", "--local", store], capture_output=True, text=True,
                       env=A._env(MEMSTORE_ADVICE="openrouter", MEMSTORE_ADVICE_MODEL=A.LEARN_MODEL))
    if r.returncode:
        raise SystemExit(f"advice failed: {(r.stderr or r.stdout)[-600:]}")
    got = json.loads(r.stdout.strip().splitlines()[-1])
    with open(os.path.join(out, "learned.json"), "w") as f:
        json.dump({"model": A.LEARN_MODEL, "runs": len(runs), "sources": sources, "pooled": got}, f, indent=1)
    print("learned", json.dumps(got)[:400], flush=True)
    route(store, out, tasks)


def route(store, out, tasks, practice=False):
    """served/<task>.md from a learned store. Train tests only for practice runs (`practice`): a version run on the
    tests its notes were learned from, to give the next round more runs to learn from, never to score it."""
    from concurrent.futures import ThreadPoolExecutor
    os.makedirs(os.path.join(out, "served"), exist_ok=True)
    s_ = split()
    bad = [t for t in tasks if s_[t] == "train" and not practice]
    if bad:
        raise SystemExit(f"{bad[0]} is a train test")
    routes = {}
    with A.LocalServer(store, os.path.join(out, "pooled.serve.log")) as s:
        def one(t):   # each routing call is one Claude Haiku 5.5 call; 6 at a time, as the claude -p endpoint runs
            persona, n = D.parse_task(t)
            # A routing call the claude -p endpoint drops (a refused connection under load) is asked again.
            for attempt in range(4):
                try:
                    got = s.post("/advice", {"question": A._request(persona, n), "max_chars": 7500})
                    break
                except urllib.error.HTTPError:
                    if attempt == 3:
                        raise
                    time.sleep(5 * (attempt + 1))
            text, situation = got.get("text") or got.get("advice") or "", got.get("situation")
            if text and not text.startswith("Situation:") and situation:
                text = f"Situation: `{situation}`\n\n{text}"
            with open(os.path.join(out, "served", f"{t}.md"), "w") as f:
                f.write((text or A.NO_ADVICE).rstrip() + "\n")
            return t, situation
        with ThreadPoolExecutor(6) as pool:
            for t, situation in pool.map(one, tasks):
                routes[t] = {"store": "pooled", "situation": situation}
    with open(os.path.join(out, "routes.json"), "w") as f:
        json.dump(routes, f, indent=0, sort_keys=True)
    print(f"routed {len(tasks)} tests, {sum(1 for v in routes.values() if v['situation'])} with a note", flush=True)


def main():
    ap = argparse.ArgumentParser(prog="python3 -m evals.adapters.dolphinbench.climb")
    sub = ap.add_subparsers(dest="cmd", required=True)
    sp = sub.add_parser("split")
    sp.add_argument("--check", action="store_true")
    sub.add_parser("folds")
    pp = sub.add_parser("pooled", help="advice from every persona's train runs in one store, routed to a split")
    pp.add_argument("out")
    pp.add_argument("--from", dest="sources", nargs="+", required=True, help="advice folders with runs/")
    pp.add_argument("--split", default="val", choices=["val", "test"])
    rp = sub.add_parser("route", help="route a split's tests in a learned store, without learning again")
    rp.add_argument("store")
    rp.add_argument("out")
    rp.add_argument("--split", required=True, choices=["train", "val", "test"])
    rp.add_argument("--tasks", help="a file of task ids, all in --split (such as climb-test-check.txt)")
    rp.add_argument("--practice", action="store_true", help="allow train: notes for practice runs, never scored")
    a = ap.parse_args()
    if a.cmd == "pooled":
        s = split()
        pooled(a.out, a.sources, sorted(t for t, v in s.items() if v == a.split))
        return
    if a.cmd == "route":
        s = split()
        tasks = sorted(t for t, v in s.items() if v == a.split)
        if a.tasks:
            want = open(a.tasks).read().split()
            if set(want) - set(tasks):
                raise SystemExit(f"tasks outside {a.split}: {sorted(set(want) - set(tasks))[:5]}")
            tasks = sorted(want)
        route(a.store, a.out, tasks, practice=a.practice)
        return
    s = split()
    if a.cmd == "split":
        bad = check(s)
        if bad:
            raise SystemExit("\n".join(bad[:20]))
        sizes = {p: {k: sum(1 for t, v in s.items() if t.startswith(p + "-") and v == k) for k in SHARES}
                 for p in D.PERSONAS}
        if not a.check:
            with open(os.path.join(SPLITS, "climb.json"), "w") as f:
                json.dump({"seed": SEED, "shares": SHARES, "sizes": sizes, "split": s}, f, indent=0, sort_keys=True)
            for k in SHARES:
                with open(os.path.join(SPLITS, f"climb-{k}.txt"), "w") as f:
                    f.write("".join(t + "\n" for t in sorted(s) if s[t] == k))
        print(json.dumps(sizes), "\nno fact or source message is in two parts")
    else:
        with open(os.path.join(SPLITS, "climb-folds.json"), "w") as f:
            json.dump({"folds": {t: 1 if v == "train" else 2 for t, v in s.items()},
                       "note": "the climb's split as advice.py folds: train 1, validation and test 2"}, f, indent=0,
                      sort_keys=True)
        print("wrote climb-folds.json")


if __name__ == "__main__":
    main()
