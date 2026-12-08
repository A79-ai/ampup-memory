#!/usr/bin/env python3
"""τ²'s AmpUp notes learned incrementally: a third of each fold's practice runs at a time (BRIEF-skills C).

The table's arms (ampup-{goal,nogoal}-1) learned each fold's advice once, from all of its practice runs. Here each
fold's store starts from the same compiled store (the goal's pristine archive: no runs, no notes) and gets its
practice runs a third at a time, in the order the table's recorder posted them (the line order of the arm's
`runs/fold<k>.jsonl`), with memstore d449757's `memstore advice` (Opus 5.5) after each third. `learn` keeps what it
learned before (crate::advice::learn): it sorts only runs it hasn't sorted, links again only when the situations or
skills changed, and rewrites a note only when its context changed or it has 5 new runs or 2 new wrong ones since it
was written (MEMSTORE_ADVICE_NOTE_MIN_NEW, default 5; NOTE_MIN_WRONG 2).

Two increments are learned here, to 1/3 and to 2/3 of the runs. The full point is the table's batch-learned stores,
as pinned (`ampup-<goal>-1/served-repaired`), served as the note alone: not learned again.

After each third (a checkpoint), for one (goal, fold):
1. **record** the third's practice runs: exactly the payloads the table's arm recorded (its advice_runs.py
   `payload`), each one's sha256 checked against the arm's `runs/fold<k>.jsonl`, one run and one reward at a time
   (d449757 has no batched POST /runs), on a server that calls no model;
2. **learn**: `memstore advice org --local` with Opus 5.5 through OpenRouter, through a meter that logs each call's
   cost and kind (sort, link, or the note it wrote: tools/meter.py);
3. **export** the map, the index and every note (`<goal>/third<i>/learned/fold<k>/`), and what changed since the
   last checkpoint: which notes are new, rewritten or kept byte for byte (`<goal>/third<i>/learned/fold<k>.json`);
4. **route** the fold's scored mini tasks as the table's arms were routed: POST /advice with the task's recorded
   opening (the arm's advice_runs.py `question`), Haiku 5.5 through OpenRouter, MEMSTORE_ADVICE_EVIDENCE=0, the
   router's shortened keys repaired (evals/advice/route_repair.py); the answer, as get_advice prints it, to
   `<goal>/third<i>/served/<task>.md`;
5. **archive** the store (scratch), its sha256 in `<goal>/logs/archives.txt`.

    python3 curve.py run <goal|nogoal> <fold> --store $AMPUP_BENCH_HOME/t2/<name> --port 9801 --meter 9811
    python3 curve.py notes <goal|nogoal>        # each checkpoint's served answers cut to the note alone
    python3 curve.py arms                       # evals/arms/tau2-banking/ampup-<goal>-notes-<point>.yaml
    python3 curve.py summary                    # notes, situations, cost per increment

`--store` names a relocated store whose `<store>.pristine` (the compiled store, relocated: evals/advice/relocate_store.py)
it starts from. A (goal, fold) that is part done resumes at the first third without an archive; a finished third is
never redone. Before each paid step the key's `limit_remaining` is read, and the step stops if its projection would
leave under FLOOR.
"""
import argparse
import hashlib
import importlib.util
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", ".."))
sys.path.insert(0, os.path.join(ROOT, "evals", "advice"))
import route_repair as RR  # noqa: E402

BIN = os.environ.get("MEMSTORE_BIN", "memstore")
KEY = os.environ.get("OPENROUTER_KEY_FILE", os.path.expanduser("~/.openrouter.key"))
SCRATCH = os.path.join(os.environ.get("AMPUP_BENCH_HOME", "/var/tmp/ampup-bench"), "exp", "skills-tau2")
MINI = os.path.join(ROOT, "evals", "splits", "tau2-banking", "mini.txt")
ADVICE = os.path.join(ROOT, "evals", "advice", "tau2-banking")
GOALS = {"goal": "ampup-goal-1", "nogoal": "ampup-nogoal-1"}
GOAL_NAMES = {"goal": "banking-service", "nogoal": "neutral"}
NO_ADVICE = "No advice for this kind of request."   # advice_runs.py's, for a task routed to no advice
THIRDS = (1, 2)       # learned here, incrementally; the full point is the batch-learned arm's
POINTS = ("third1", "third2", "full")
OPUS = "anthropic/claude-opus-5.5"
HAIKU = "anthropic/claude-haiku-5.5"
OFF = {"MEMSTORE_EMBED": "local", "MEMSTORE_EXTRACT": "off", "MEMSTORE_COMPILE": "off",
       "MEMSTORE_ADVICE_LEARN": "off", "MEMSTORE_JUDGE": "off",
       "MEMSTORE_RUNS_PER_DAY": "100000", "MEMSTORE_LOG_PER_DAY": "100000"}
KEYLIKE = re.compile(r"(_API_KEY|_KEY|_TOKEN)$|SECRET|PASSWORD")

FLOOR = 40.0              # the lead's rule (2026-10-21): no paid step that would leave the shared key under $40
LEARN_PROJECTION = 5.0    # a third's learn at most (Opus; the batch learn of a whole fold cost $4.0-4.5)
ROUTE_PROJECTION = 0.25   # a checkpoint's routing (Haiku, 24-25 tasks: about $0.09)


def budget(projection, what):
    """The key's limit_remaining (GET /api/v1/key; the key is never printed) before a paid step: stop if the step's
    projection would leave under FLOOR."""
    k = open(KEY).read().strip()
    req = urllib.request.Request("https://openrouter.ai/api/v1/key", headers={"Authorization": "Bearer " + k})
    left = json.load(urllib.request.urlopen(req, timeout=30))["data"]["limit_remaining"]
    print(f"{what}: OpenRouter limit_remaining ${left:.2f}, projection ${projection:.2f}", flush=True)
    if left is not None and left - projection < FLOOR:
        raise SystemExit(f"{what}: ${left:.2f} left - ${projection:.2f} < ${FLOOR:.0f}: stopped (report to the lead)")
    return left


def env(**extra):
    """The environment every memstore step runs in: no key of the shell's, models off unless named."""
    e = {k: v for k, v in os.environ.items() if not KEYLIKE.search(k) and not k.startswith("MEMSTORE_")}
    e.update(OFF)
    e.update(extra)
    return e


def load(goal):
    """The table arm's advice_runs.py (practice, payload, question, folds): its own module."""
    path = os.path.join(ADVICE, GOALS[goal], "advice_runs.py")
    spec = importlib.util.spec_from_file_location(f"advice_runs_{goal}", path)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def pinned(goal, k):
    """The fold's practice runs as the table's arm recorded them, in the order it posted them."""
    return [json.loads(l) for l in open(os.path.join(ADVICE, GOALS[goal], "runs", f"fold{k}.jsonl"))]


def cuts(n):
    """Where the thirds of n runs end: [0, n/3, 2n/3, n], rounded."""
    return [0, round(n / 3), round(2 * n / 3), n]


def mini():
    return [l.strip() for l in open(MINI) if l.strip() and not l.startswith("#")]


def mini_ids(base, k):
    """The mini tasks this fold's store routes (folds.json: fold k's tasks are served by fold k's store)."""
    fold = set(base.folds()[k])
    return [t for t in mini() if t in fold]


def post(url, path, body, timeout=600):
    req = urllib.request.Request(url.rstrip("/") + path, data=json.dumps(body).encode(), method="POST",
                                 headers={"content-type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


class Proc:
    """A background process with its log; stopped with SIGTERM, then SIGKILL after 20 s (memstore serve --local may
    hang after "shutting down", with everything it was sent committed)."""

    def __init__(self, argv, log, e=None):
        self.log = log
        self.f = open(log, "ab")
        self.p = subprocess.Popen(argv, stdout=self.f, stderr=subprocess.STDOUT, env=e or env())

    def stop(self):
        if self.p.poll() is None:
            self.p.send_signal(signal.SIGTERM)
            for _ in range(20):
                if self.p.poll() is not None:
                    break
                time.sleep(1)
            if self.p.poll() is None:
                self.p.kill()
                self.p.wait()
        self.f.close()


def serve(store, port, log, **extra):
    """`memstore serve org <port> --local <store>`, once this server (not another on the port) answers."""
    start = os.path.getsize(log) if os.path.exists(log) else 0
    p = Proc([BIN, "serve", "org", str(port), "--local", store], log, env(**extra))
    for _ in range(180):
        if p.p.poll() is not None:
            raise SystemExit(f"the server exited: {log}")
        with open(log, "rb") as f:
            f.seek(start)
            up = f"serving memory_org on 127.0.0.1:{port}".encode() in f.read()
        if up:
            try:
                urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=5).read()
                return p
            except Exception:
                pass
        time.sleep(1)
    p.stop()
    raise SystemExit(f"the server didn't come up: {log}")


def meter(port, log):
    p = Proc([sys.executable, os.path.join(HERE, "tools", "meter.py"), str(port), log],
             log.replace(".jsonl", ".meter.log"))
    for _ in range(30):
        try:
            urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=2)
        except urllib.error.HTTPError:
            return p   # it answers (501 for GET): up
        except Exception:
            time.sleep(0.5)
    p.stop()
    raise SystemExit(f"the meter didn't come up on {port}")


def usage(log):
    calls = [json.loads(l) for l in open(log)] if os.path.exists(log) else []
    by = {}
    for c in calls:
        b = by.setdefault(c.get("kind") or "unknown", {"calls": 0, "cost": 0.0, "in": 0, "out": 0})
        b["calls"] += 1
        b["cost"] += c.get("cost") or 0
        b["in"] += c.get("in") or 0
        b["out"] += c.get("out") or 0
    return {"calls": len(calls), "cost": round(sum(c.get("cost") or 0 for c in calls), 6),
            "failed": sum(c.get("status") != 200 for c in calls), "by_kind": by}, calls


def export(url, out):
    """The map, the index and every note the map holds, as get_episode prints them."""
    os.makedirs(out, exist_ok=True)
    ms = RR.Memstore(url)
    raw = ms.doc("advice/map")
    m = json.loads(raw) if raw else {}
    with open(os.path.join(out, "map.json"), "w") as f:
        json.dump(m, f, indent=1, sort_keys=True)
        f.write("\n")
    with open(os.path.join(out, "index.md"), "w") as f:
        f.write((ms.doc("advice/index") or "").rstrip() + "\n")
    bodies = {}
    for k in sorted((m.get("notes") or {})):
        body = ms.doc(f"advice/{k}")
        bodies[k] = body
        with open(os.path.join(out, k.replace("/", "__") + ".md"), "w") as f:
            f.write((body or "").rstrip() + "\n")
    return m, bodies


def label_key(label, keys):
    """A note call's situation label ("<category>: <situation>") as its map key."""
    if not label:
        return None
    parts = label.split(": ")
    for i in range(1, len(parts)):
        k = RR.key(": ".join(parts[:i]), ": ".join(parts[i:]))
        if k in keys:
            return k
    return None


def changes(prev_map, prev_bodies, m, bodies, runs_by_id, calls):
    """Each note now: new, rewritten or kept (and kept byte for byte), with its runs and what writing it cost."""
    cost = {}
    for c in calls:
        if c.get("kind") == "note" and c.get("status") == 200:
            k = label_key(c.get("situation"), set(m.get("notes") or {}) | set((prev_map or {}).get("notes") or {}))
            cost[k] = cost.get(k, 0.0) + (c.get("cost") or 0)
    runs = {}
    for rid, (c, s) in (m.get("assign") or {}).items():
        r = runs.setdefault(RR.key(c, s), {"runs": 0, "wrong": 0})
        r["runs"] += 1
        r["wrong"] += runs_by_id.get(rid, {}).get("reward", 1) < 0
    out = {}
    was = (prev_map or {}).get("notes") or {}
    for k, h in sorted((m.get("notes") or {}).items()):
        if k not in was:
            st = "new"
        elif was[k] != h:
            st = "rewritten"
        else:
            st = "kept"
            if (bodies.get(k) or "").rstrip() != (prev_bodies.get(k) or "").rstrip():
                st = "kept-but-differs"   # never expected: a kept note is the same document version
        out[k] = {"status": st, **runs.get(k, {"runs": 0, "wrong": 0}), "cost": round(cost.get(k, 0.0), 6),
                  "written_from": (m.get("written") or {}).get(k)}
    sits = sorted(RR.key(c, s) for c, cv in (m.get("categories") or {}).items() for s in (cv.get("situations") or {}))
    return {"situations": len(sits), "notes": len(out), "linked": sum(
        bool(sv.get("skills")) for cv in (m.get("categories") or {}).values()
        for sv in (cv.get("situations") or {}).values()),
        "no_note": [k for k in sits if k not in out], "by_note": out,
        "note_calls_unmatched": round(cost.get(None, 0.0), 6)}


def record_and_learn(a, base, store, url, logs, runlog, practice, todo, tag, k, i, c, n):
    """Steps 1 and 2 of a checkpoint: record the third's practice runs, then learn (paid). (spent, calls, learned)."""
    # 1. record
    print(f"{tag} third {i}: record runs {c[i - 1] + 1}-{c[i]} of {n}", flush=True)
    srv = serve(store, a.port, os.path.join(logs, f"serve-fold{k}-third{i}-record.log"),
                MEMSTORE_ADVICE_ROUTE="off")
    try:
        with open(runlog, "a") as f:
            for p in todo:
                run_, rw = base.payload(json.load(open(practice[p["key"]][4])))
                digest = hashlib.sha256(json.dumps([run_, rw], sort_keys=True).encode()).hexdigest()
                if digest != p["sha256"]:
                    raise SystemExit(f"{p['key']}: payload sha256 {digest} isn't the pinned {p['sha256']}")
                rid = post(url, "/runs", run_)["run_id"]
                post(url, "/runs/reward", {"run_id": rid, **rw})
                f.write(json.dumps({"key": p["key"], "task": p["task"], "third": i, "run_id": rid,
                                    "reward": rw["reward"], "sha256": digest}) + "\n")
                f.flush()
    finally:
        srv.stop()

    # 2. learn
    ulog = os.path.join(logs, f"usage-learn-fold{k}-third{i}.jsonl")
    if os.path.exists(ulog):
        os.rename(ulog, ulog + f".aborted-{int(time.time())}")
    gate = os.environ.get("CURVE_GATE")   # a file to wait for before paying: the first pipeline's checkpoint
    while gate and not os.path.exists(gate):
        time.sleep(10)
    budget(LEARN_PROJECTION, f"{tag} third {i} learn")
    mp = meter(a.meter, ulog)
    try:
        p = subprocess.run([BIN, "advice", "org", "--local", store], capture_output=True, text=True,
                           env=env(MEMSTORE_ADVICE="openrouter", MEMSTORE_ADVICE_MODEL=OPUS,
                                   MEMSTORE_ADVICE_KEY_FILE=KEY,
                                   MEMSTORE_ADVICE_URL=f"http://127.0.0.1:{a.meter}/api/v1"))
    finally:
        mp.stop()
    with open(os.path.join(logs, f"learn-fold{k}-third{i}.log"), "w") as f:
        f.write(p.stderr + p.stdout)
    if p.returncode != 0:
        raise SystemExit(f"{tag} third {i}: learn failed ({p.returncode}): {p.stderr[-800:]}")
    learned = json.loads([l for l in p.stdout.splitlines() if l.startswith("{")][-1])
    spent, calls = usage(ulog)
    print(f"{tag} third {i}: {json.dumps(learned)} ${spent['cost']:.2f}", flush=True)
    return spent, calls, learned


def run(a):
    goal, k = a.goal, a.fold
    base = load(goal)
    here = os.path.join(HERE, goal)
    logs = os.path.join(here, "logs")
    os.makedirs(logs, exist_ok=True)
    os.makedirs(os.path.join(here, "runs"), exist_ok=True)
    arch = os.path.join(SCRATCH, "archives")
    os.makedirs(arch, exist_ok=True)
    store = a.store.rstrip("/")
    if not os.path.isdir(store + ".pristine"):
        raise SystemExit(f"no {store}.pristine")
    url = f"http://127.0.0.1:{a.port}"
    pins = pinned(goal, k)
    c = cuts(len(pins))
    practice = {"/".join(r[:4]): r for r in base.practice()}
    runlog = os.path.join(here, "runs", f"fold{k}.jsonl")
    tag = f"{goal} fold {k}"

    done = [i for i in THIRDS if os.path.exists(os.path.join(arch, f"{goal}-fold{k}-third{i}.tgz"))]
    first = (max(done) + 1) if done else 1
    if first > max(THIRDS):
        print(f"{tag}: every third done")
        return
    resume = a.from_route   # the store as a learn left it, its checkpoint not yet routed: route it, never learn again
    if resume:
        got = [json.loads(l) for l in open(runlog)]
        ulog = os.path.join(logs, f"usage-learn-fold{k}-third{first}.jsonl")
        llog = os.path.join(logs, f"learn-fold{k}-third{first}.log")
        if len(got) != c[first] or {r["third"] for r in got[c[first - 1]:]} != {first} or not os.path.exists(llog):
            raise SystemExit(f"{tag}: third {first} isn't recorded and learned whole: can't resume at its routing")
        learned = json.loads([l for l in open(llog) if l.startswith("{")][-1])
        if learned["learned"]["runs"] != c[first]:
            raise SystemExit(f"{tag}: the learn log of third {first} read {learned['learned']['runs']} runs")
        print(f"{tag}: resume third {first} at its routing, on the store as its learn left it", flush=True)
    elif first == 1:
        if os.path.exists(runlog):
            raise SystemExit(f"{runlog} exists but no third is archived: start over by hand")
        print(f"{tag}: reset {store} from its pristine copy", flush=True)
        shutil.rmtree(store, ignore_errors=True)
        subprocess.run(["cp", "-cR", store + ".pristine", store], check=True)
    else:
        prev = os.path.join(arch, f"{goal}-fold{k}-third{first - 1}.tgz")
        print(f"{tag}: resume at third {first}: restore {prev}", flush=True)
        shutil.rmtree(store, ignore_errors=True)
        subprocess.run(["tar", "-C", os.path.dirname(store), "-xzf", prev], check=True)
        recorded = [json.loads(l) for l in open(runlog)] if os.path.exists(runlog) else []
        keep = [r for r in recorded if r["third"] < first]
        with open(runlog, "w") as f:   # a third recorded but not archived is recorded again on the restored store
            f.write("".join(json.dumps(r) + "\n" for r in keep))

    prev_map, prev_bodies = None, {}
    if first > 1:
        pdir = os.path.join(here, f"third{first - 1}", "learned", f"fold{k}")
        prev_map = json.load(open(os.path.join(pdir, "map.json")))
        prev_bodies = {n: open(os.path.join(pdir, n.replace("/", "__") + ".md")).read()
                       for n in (prev_map.get("notes") or {})}

    for i in range(first, max(THIRDS) + 1):
        tdir = os.path.join(here, f"third{i}")
        os.makedirs(os.path.join(tdir, "served"), exist_ok=True)
        os.makedirs(os.path.join(tdir, "learned"), exist_ok=True)

        todo = pins[c[i - 1]:c[i]]
        if resume and i == first:
            spent, calls = usage(ulog)
            with open(os.path.join(logs, "router-repairs.jsonl"), "a"):
                pass
            keep = [l for l in open(os.path.join(logs, "router-repairs.jsonl"))
                    if (json.loads(l)["fold"], json.loads(l)["third"]) != (k, i)]
            with open(os.path.join(logs, "router-repairs.jsonl"), "w") as f:   # the aborted routing's, dropped
                f.write("".join(keep))
        else:
            spent, calls, learned = record_and_learn(a, base, store, url, logs, runlog, practice, todo, tag, k, i,
                                                     c, len(pins))

        # 3 + 4. export, route
        rlog = os.path.join(logs, f"usage-route-fold{k}-third{i}.jsonl")
        if os.path.exists(rlog):   # an aborted routing's calls: kept apart, counted in the spend, not in this routing
            os.rename(rlog, rlog + f".aborted-{int(time.time())}")
        budget(ROUTE_PROJECTION, f"{tag} third {i} route")
        mp = meter(a.meter, rlog)
        slog = os.path.join(logs, f"serve-fold{k}-third{i}-route.log")
        srv = serve(store, a.port, slog, MEMSTORE_ADVICE_EVIDENCE="0", MEMSTORE_ADVICE_ROUTE="openrouter",
                    MEMSTORE_ADVICE_ROUTE_MODEL=HAIKU, MEMSTORE_ADVICE_ROUTE_KEY_FILE=KEY,
                    MEMSTORE_ADVICE_ROUTE_URL=f"http://127.0.0.1:{a.meter}/api/v1")
        try:
            m, bodies = export(url, os.path.join(tdir, "learned", f"fold{k}"))
            by_id = {json.loads(l)["run_id"]: json.loads(l) for l in open(runlog)}
            ch = changes(prev_map, prev_bodies, m, bodies, by_id, calls)
            routes = {}
            for t in mini_ids(base, k):
                at = os.path.getsize(slog)
                t0 = time.time()
                got = post(url, "/advice", {"question": base.question(t)})
                ms = round(1000 * (time.time() - t0))
                said, fixed = None, None
                if not got.get("advice"):
                    said = RR.named_since(slog, at)
                    if said is not None:
                        fixed = RR.repair(RR.Memstore(url), said)
                        with open(os.path.join(logs, "router-repairs.jsonl"), "a") as f:
                            f.write(json.dumps({"fold": k, "third": i, "task": t, "named": said,
                                                "key": fixed[0] if fixed else None}) + "\n")
                        if fixed:
                            got = {"situation": fixed[0], "advice": fixed[1]}
                text = f"Situation: `{got['situation']}`\n\n{got['advice']}" if got.get("advice") else NO_ADVICE
                with open(os.path.join(tdir, "served", f"{t}.md"), "w") as f:
                    f.write(text.rstrip() + "\n")
                routes[t] = {"fold": k, "situation": got.get("situation") if got.get("advice") else None, "ms": ms,
                             **({"repaired_from": said} if fixed else {}),
                             **({"unmatched": said} if said and not fixed else {})}
            with open(os.path.join(tdir, f"routes-fold{k}.json"), "w") as f:
                json.dump(routes, f, indent=0, sort_keys=True)
                f.write("\n")
        finally:
            srv.stop()
            mp.stop()
        rspent, _ = usage(rlog)
        recorded = [json.loads(l) for l in open(runlog)]
        summary = {"goal": goal, "fold": k, "third": i, "runs": len(recorded),
                   "right": sum(r["reward"] > 0 for r in recorded), "runs_this_third": len(todo),
                   "learned": learned, "learn_cost": spent, "route_cost": rspent, **ch}
        with open(os.path.join(tdir, "learned", f"fold{k}.json"), "w") as f:
            json.dump(summary, f, indent=1)
            f.write("\n")
        st = {s: sum(v["status"] == s for v in ch["by_note"].values()) for s in ("new", "rewritten", "kept")}
        print(f"{tag} third {i}: {len(recorded)} runs, {ch['situations']} situations, {ch['notes']} notes {st}; "
              f"routed {len(routes)} (${rspent['cost']:.2f})", flush=True)

        # 5. archive
        out = os.path.join(arch, f"{goal}-fold{k}-third{i}.tgz")
        subprocess.run(["tar", "-C", os.path.dirname(store), "-czf", out + ".part", os.path.basename(store)],
                       check=True)
        os.rename(out + ".part", out)
        h = hashlib.sha256(open(out, "rb").read()).hexdigest()
        with open(os.path.join(logs, "archives.txt"), "a") as f:
            f.write(f"{h}  {out}\n")
        prev_map, prev_bodies = m, bodies
    print(f"{tag}: done", flush=True)


def _split_served():
    """evals/advice/swe-context-bench/split_served.py: the notes-only rule (its parse and prefaces)."""
    path = os.path.join(ROOT, "evals", "advice", "swe-context-bench", "split_served.py")
    spec = importlib.util.spec_from_file_location("split_served", path)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def notes_only(text, ss=None):
    """A served answer cut to the note alone: split_served.py's rule, with τ²'s no-advice answer. The Situation line,
    memstore's note-only preface and the text before the first `\\n## Procedure:`, byte for byte; a file with no
    note gets the no-advice answer."""
    if text == NO_ADVICE + "\n":
        return text
    ss = ss or _split_served()
    situation, note, _ = ss.parse(text)
    return f"{situation}\n\n{ss.PREFACE[(True, False)]}\n\n{note}\n" if note else NO_ADVICE + "\n"


def content_hash(folder):
    sys.path.insert(0, ROOT)
    from evals import specs
    return specs.content_hash(folder)


def notes(a):
    """Each checkpoint's served answers cut to the note alone: <goal>/<point>/notes/<task>.md for the 74 mini tasks.
    The thirds' come from their own served/; the full point's from the table arm's pinned served-repaired/."""
    ss = _split_served()
    names = [f"{t}.md" for t in mini()]
    for point in (a.points or POINTS):
        src = (os.path.join(ADVICE, GOALS[a.goal], "served-repaired") if point == "full"
               else os.path.join(HERE, a.goal, point, "served"))
        out = os.path.join(HERE, a.goal, point, "notes")
        have = sorted(f for f in os.listdir(src) if f.endswith(".md"))
        if not set(names) <= set(have):
            raise SystemExit(f"{src} lacks {sorted(set(names) - set(have))[:3]}")
        os.makedirs(out, exist_ok=True)
        for n in set(os.listdir(out)) - set(names):
            os.remove(os.path.join(out, n))
        counts = {"files": 0, "note": 0, "no_advice": 0, "from_no_advice": 0, "procedures_dropped": 0}
        for n in names:
            text = open(os.path.join(src, n)).read()
            cut = notes_only(text, ss)
            counts["files"] += 1
            counts["note"] += cut != NO_ADVICE + "\n"
            counts["no_advice"] += cut == NO_ADVICE + "\n"
            counts["from_no_advice"] += text == NO_ADVICE + "\n"
            counts["procedures_dropped"] += "\n## Procedure:" in text
            with open(os.path.join(out, n), "w") as f:
                f.write(cut)
        rel = lambda p: os.path.relpath(p, ROOT)  # noqa: E731
        meta = {"from": rel(src), "from_files": len(names), "rule": " ".join(notes_only.__doc__.split(":", 1)[1].split()),
                "script": rel(os.path.abspath(__file__)), **counts, "sha256": content_hash(rel(out))}
        if point == "full":
            meta["from_pinned_sha256"] = content_hash(rel(src))
        with open(os.path.join(HERE, a.goal, point, "split.json"), "w") as f:
            json.dump(meta, f, indent=1)
            f.write("\n")
        print(json.dumps({"goal": a.goal, "point": point, **counts, "sha256": meta["sha256"]}))


WHEN = {"third1": "the first third of each fold's practice runs, learned incrementally from the goal's pristine "
                  "compiled store",
        "third2": "the first two thirds of each fold's practice runs, learned a third at a time from the goal's "
                  "pristine compiled store",
        "full": "all of each fold's practice runs: the table arm's batch-learned notes, as pinned and served by "
                f"ampup-<goal>, not learned again"}


def arms(a):
    """evals/arms/tau2-banking/ampup-<goal>-notes-<point>.yaml: the table's AmpUp arm with its advice cut to the
    note alone, at a point of experience; nothing else changes (the same KB_search build, prompt and serving)."""
    for goal in GOALS:
        src = os.path.join(ROOT, "evals", "arms", "tau2-banking", f"ampup-{goal}.yaml")
        base = open(src).read()
        for point in POINTS:
            name = f"ampup-{goal}-notes-{point}"
            meta = json.load(open(os.path.join(HERE, goal, point, "split.json")))
            rel = os.path.relpath(os.path.join(HERE, goal, point, "notes"), ROOT)
            if content_hash(rel) != meta["sha256"]:
                raise SystemExit(f"{rel} changed since its split.json")
            kind = re.search(r"^kind: (\S+)$", base, re.M).group(1)
            desc = (f"ampup-{goal} at a point of experience, its advice cut to the note alone (BRIEF-skills C): the "
                    f"same memstore KB_search build and memstore_advice prompt, but each task gets only the note "
                    f"memstore d449757 learned, under the {GOAL_NAMES[goal]} goal, from {WHEN[point].replace('<goal>', goal)} "
                    f"(evals/advice/tau2-banking/ampup-curve-1), routed by Haiku 5.5 from the task's opening as the "
                    f"table's arms were (router keys repaired), and cut to the text before the first `## Procedure:`. "
                    f"A task routed to a situation with no note gets no advice.")
            out = [f"name: {name}", f"kind: {kind}", "levels: [1, 3]", "description: >"]
            cur = " "
            for w in desc.split(" "):
                if len(cur) + len(w) + 1 > 118:
                    out.append(cur.rstrip())
                    cur = " "
                cur += " " + w
            out.append(cur.rstrip())
            out += ["tau2: {retrieval_config: memstore_advice}",
                    "build: {kind: workspace, spec: tau2-banking/memstore, scope: team:taubank}",
                    "serve: {ranking: {recency: false, diverse: false}}   # the memstore search-only arm's",
                    "# One file per mini task, `<task id>.md`: the note alone, or the no-advice answer. Pinned by "
                    "sha256",
                    "# (evals.specs.content_hash of the folder); how it was cut is in the folder's split.json.",
                    "advice:",
                    "  kind: files",
                    f"  path: {rel}",
                    f"  sha256: {meta['sha256']}   # {meta['files']} files, the 74 mini tasks; "
                    f"{meta['no_advice']} get no advice",
                    f"  cut_from: {meta['from']}", ""]
            with open(os.path.join(ROOT, "evals", "arms", "tau2-banking", f"{name}.yaml"), "w") as f:
                f.write("\n".join(out))
            print(json.dumps({"arm": name, "advice": rel, "sha256": meta["sha256"], "no_advice": meta["no_advice"]}))


def summary(a):
    rows = []
    for goal in GOALS:
        for i in THIRDS:
            for k in (1, 2, 3):
                p = os.path.join(HERE, goal, f"third{i}", "learned", f"fold{k}.json")
                if os.path.exists(p):
                    s = json.load(open(p))
                    st = {x: sum(v["status"] == x for v in s["by_note"].values()) for x in ("new", "rewritten", "kept")}
                    rows.append({"goal": goal, "third": i, "fold": k, "runs": s["runs"], "right": s["right"],
                                 "situations": s["situations"], "notes": s["notes"], "linked": s["linked"], **st,
                                 "learn_calls": s["learn_cost"]["calls"], "learn_cost": s["learn_cost"]["cost"],
                                 "route_cost": s["route_cost"]["cost"]})
    print(json.dumps(rows, indent=1))


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("goal", choices=list(GOALS))
    r.add_argument("fold", type=int, choices=(1, 2, 3))
    r.add_argument("--store", required=True)
    r.add_argument("--port", type=int, required=True)
    r.add_argument("--meter", type=int, required=True)
    r.add_argument("--from-route", action="store_true",
                   help="the first unarchived third is recorded and learned, its routing failed: route it on the store "
                        "as it is (no reset, no learn), then go on")
    n = sub.add_parser("notes")
    n.add_argument("goal", choices=list(GOALS))
    n.add_argument("--points", nargs="+", choices=POINTS)
    sub.add_parser("arms")
    sub.add_parser("summary")
    a = ap.parse_args()
    {"run": run, "notes": notes, "arms": arms, "summary": summary}[a.cmd](a)


if __name__ == "__main__":
    main()
