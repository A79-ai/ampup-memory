#!/usr/bin/env python3
"""LongMemEval's AmpUp notes learned incrementally: a third of the dev practice runs at a time (BRIEF-skills C).

The table's arms (ampup-{goal,nogoal}-1) learned their advice once, from all 101 dev practice runs (one fold). Here
each goal's store starts from the same compiled store (the pristine archive: the goal's library, no runs, no notes)
and gets the practice runs a third at a time, in the order the table's recorder posted them (the line order of
`ampup-<goal>-1/runs/fold1.jsonl`, the same in both goals), with memstore d449757's `memstore advice` (Opus 5.5) after
each third. `learn` keeps what it learned before (crate::advice::learn): it sorts only runs it hasn't sorted, links
again only when the situations or skills changed, and rewrites a note only when its context changed or it has 5 new
runs or 2 new wrong ones since it was written (MEMSTORE_ADVICE_NOTE_MIN_NEW, default 5; NOTE_MIN_WRONG 2). A situation
gets its first note once 2 of its runs went wrong (`--min-wrong`, default 2, as the table's learn).

Two checkpoints are learned here, `third1` (runs 1-34) and `third2` (runs 1-67). The third point, `full` (all 101), is
the table's batch-learned store as it was served (`ampup-<goal>-1/served-repaired`): never learned again.

After each third (a checkpoint), for one goal:
1. **record** the third's practice runs: exactly the payloads the table's arm recorded (its advice_runs.py `payload`),
   each one's sha256 checked against the arm's `runs/fold1.jsonl`, one run and one reward at a time (d449757 has no
   batched POST /runs), on a server that calls no model;
2. **learn**: `memstore advice org --local` with Opus 5.5 through OpenRouter, through a meter that logs each call's
   cost and kind (sort, link, or the note it wrote: tools/meter.py);
3. **export** the map, the index and every note (`<goal>/<checkpoint>/learned/`), and what changed since the last
   checkpoint: which notes are new, rewritten or kept byte for byte (`<goal>/<checkpoint>/learned.json`);
4. **route** the 120 mini questions as the table's arms were routed: POST /advice with the question's text, Haiku 5.5
   through OpenRouter, MEMSTORE_ADVICE_EVIDENCE=0, the router's shortened keys repaired (evals/advice/route_repair.py);
   the answer, as get_advice prints it, to `<goal>/<checkpoint>/served/<question id>.md`;
5. **scan** each served file for its own question's expected answer and redact a non-number match, by the table's rule
   (advice_runs.py `scan --redact`; `<goal>/<checkpoint>/leaks.json`);
6. **archive** the store (scratch), its sha256 in `<goal>/logs/archives.txt`.

    python3 curve.py restore <goal|nogoal>     # the pristine archive, sha-checked, relocated under $AMPUP_BENCH_HOME/lsc
    python3 curve.py run <goal|nogoal> --port 9851 --meter 9861
    python3 curve.py notes <goal|nogoal>       # each checkpoint's served answers, and full's, cut to the note alone
    python3 curve.py k0                        # the 0-runs point: no note, so every question gets no advice
    python3 curve.py leakcheck                 # every served notes folder checked again: numbers only
    python3 curve.py arms                      # evals/arms/longmemeval/ampup-<goal>-notes-<checkpoint>.yaml
    python3 curve.py summary                   # notes, situations, cost per increment

A goal that is part done resumes at the first checkpoint without an archive; a finished checkpoint is never redone.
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
LME = os.path.dirname(HERE)
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", ".."))
sys.path.insert(0, os.path.join(ROOT, "evals", "advice"))
import route_repair as RR  # noqa: E402
import relocate_store as RS  # noqa: E402

BIN = os.environ.get("MEMSTORE_BIN", os.path.expanduser("~/memstore-bundles/darwin/memstore-d449757"))
KEY = os.environ.get("OPENROUTER_KEY_FILE", os.path.expanduser("~/ampup/or.key"))
BENCH_HOME = os.environ.get("AMPUP_BENCH_HOME", "/var/tmp/ampup-bench")
SCRATCH = os.path.join(BENCH_HOME, "exp", "skills-lme")
LINK = os.path.join(BENCH_HOME, "lsc")   # -> SCRATCH/stores: a short root, so a relocated path can match the recorded length
ARCHIVES = os.path.join(BENCH_HOME, "lme")
GOALS = {   # the table's advice folder, the store its pristine archive holds, and the archive's sha256 (README)
    "goal": {"dir": "ampup-goal-1", "lib": "lib-longmemeval",
             "pristine_sha256": "a61edd15f493dfc0fb5e66e0384264feb6c7f219e460580635bdb53d3f49ee5b"},
    "nogoal": {"dir": "ampup-nogoal-1", "lib": "lib-neutral",
               "pristine_sha256": "1ac59ba983f2b35047f0a5f4157eafeb9607be31587eb68b7a70233f7d62b528"},
}
CHECKPOINTS = ("third1", "third2")   # learned here; "full" is the table's batch-learned store
POINTS = ("third1", "third2", "full")
NO_ADVICE = "No advice for this kind of question."
OPUS = "anthropic/claude-opus-5.5"
HAIKU = "anthropic/claude-haiku-5.5"
OFF = {"MEMSTORE_EMBED": "local", "MEMSTORE_EXTRACT": "off", "MEMSTORE_COMPILE": "off",
       "MEMSTORE_ADVICE_LEARN": "off", "MEMSTORE_JUDGE": "off",
       "MEMSTORE_RUNS_PER_DAY": "100000", "MEMSTORE_LOG_PER_DAY": "100000"}
KEYLIKE = re.compile(r"(_API_KEY|_KEY|_TOKEN)$|SECRET|PASSWORD")

FLOOR = 40.0              # the lead's rule (2026-10-21): no paid step that would leave the shared key under $40
LEARN_PROJECTION = 2.0    # a third's learn at most (Opus; the batch learn of all 101 runs cost $0.33-0.35)
ROUTE_PROJECTION = 0.5    # a checkpoint's routing (Haiku, 120 questions: $0.03-0.16 in the table)


def bounds(n, parts=3):
    """The cumulative run counts after each part: thirds of n, rounded (101 -> 34, 67, 101)."""
    return [round(n * i / parts) for i in range(parts + 1)]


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


def base_dir(goal):
    return os.path.join(LME, GOALS[goal]["dir"])


def load(goal):
    """The table arm's advice_runs.py (payload, question, folds, leaks, scan): its own module, reading its own folder."""
    path = os.path.join(base_dir(goal), "advice_runs.py")
    spec = importlib.util.spec_from_file_location(f"advice_runs_{goal}", path)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def split_module():
    """orca-bench/runs/ampup-split-1/split.py: the notes-only rule of the table's split arms."""
    spec = importlib.util.spec_from_file_location(
        "ampup_split", os.path.join(ROOT, "orca-bench", "runs", "ampup-split-1", "split.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def pinned(goal):
    """The table's recorded practice runs, in the order its recorder posted them."""
    with open(os.path.join(base_dir(goal), "runs", "fold1.jsonl")) as f:
        return [json.loads(line) for line in f if line.strip()]


def increments(goal):
    """{checkpoint: the pinned runs it adds}, thirds of the recorder's order."""
    rows = pinned(goal)
    b = bounds(len(rows))
    return {f"third{i}": rows[b[i - 1]:b[i]] for i in range(1, 4)}


def trace_of(base, key):
    """A pinned run's practice trace: key is `<question>/<session>/<arm>/<run>`."""
    qid, session, arm, run = key.split("/")
    with open(os.path.join(base.ROOT, "results", "longmemeval", session, "traces", arm, run, f"{qid}.json")) as f:
        return json.load(f)


def digest(run_, rw):
    return hashlib.sha256(json.dumps([run_, rw], sort_keys=True).encode()).hexdigest()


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
    calls = [json.loads(line) for line in open(log)] if os.path.exists(log) else []
    by = {}
    for c in calls:
        b = by.setdefault(c.get("kind") or "unknown", {"calls": 0, "cost": 0.0, "in": 0, "out": 0})
        b["calls"] += 1
        b["cost"] = round(b["cost"] + (c.get("cost") or 0), 6)
        b["in"] += c.get("in") or 0
        b["out"] += c.get("out") or 0
    return {"calls": len(calls), "cost": round(sum(c.get("cost") or 0 for c in calls), 6),
            "failed": sum(c.get("status") != 200 for c in calls), "by_kind": by}, calls


def export(url, out):
    """The map, the index and every note the map holds, as kept (get_episode's text without its version line)."""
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
    for k in sorted(m.get("notes") or {}):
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
        if c.get("kind") == "note":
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
    return {"situations": len(sits), "categories": len(m.get("categories") or {}), "notes": len(out),
            "linked": sum(bool(sv.get("skills")) for cv in (m.get("categories") or {}).values()
                          for sv in (cv.get("situations") or {}).values()),
            "runs_by_situation": {k: runs.get(k, {"runs": 0, "wrong": 0}) for k in sits},
            "no_note": [k for k in sits if k not in out], "by_note": out,
            "note_calls_unmatched": round(cost.get(None, 0.0), 6)}


def stores():
    p = os.path.join(SCRATCH, "stores.json")
    return json.load(open(p)) if os.path.exists(p) else {}


def restore(a):
    """The goal's pristine compiled store from its archive (sha256 checked), relocated to a path of its own under LINK,
    as `<store>.pristine` (evals/advice/relocate_store.py). Never compiled again."""
    g = GOALS[a.goal]
    arch = os.path.join(ARCHIVES, f"{g['lib']}.pristine.tgz")
    h = hashlib.sha256(open(arch, "rb").read()).hexdigest()
    if h != g["pristine_sha256"]:
        raise SystemExit(f"{arch}: sha256 {h}, not the pinned {g['pristine_sha256']}")
    if not os.path.islink(LINK):
        os.makedirs(os.path.join(SCRATCH, "stores"), exist_ok=True)
        os.symlink(os.path.join(SCRATCH, "stores"), LINK)
    tmp = os.path.join(SCRATCH, "extract", a.goal)
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    subprocess.run(["tar", "-C", tmp, "-xzf", arch], check=True)
    src = os.path.join(tmp, f"{g['lib']}.pristine")
    dest = RS.suggest(src, f"lme-{a.goal}", LINK)
    out = RS.relocate(src, dest, move=True)
    shutil.rmtree(tmp, ignore_errors=True)
    s = stores()
    s[a.goal] = {"store": dest, "pristine": out, "archive": arch, "archive_sha256": h}
    with open(os.path.join(SCRATCH, "stores.json"), "w") as f:
        json.dump(s, f, indent=1)
    print(json.dumps(s[a.goal]))


def scan(base, folder):
    """advice_runs.py `scan --redact` on a checkpoint's served folder: the table's leak rule, run as it is (its module
    pointed at this folder). Returns what it found."""
    base.SERVED = folder
    base.HERE = os.path.dirname(folder)   # leaks.json goes beside served/
    rc = base.scan(argparse.Namespace(redact=True))
    if rc:
        raise SystemExit(f"{folder}: a leak was left")
    return json.load(open(os.path.join(base.HERE, "leaks.json")))


def run(a):
    goal = a.goal
    base = load(goal)
    here = os.path.join(HERE, goal)
    logs = os.path.join(here, "logs")
    os.makedirs(logs, exist_ok=True)
    arch = os.path.join(SCRATCH, "archives")
    os.makedirs(arch, exist_ok=True)
    st = stores().get(goal)
    if not st:
        raise SystemExit(f"no restored store for {goal}: python3 curve.py restore {goal}")
    store = st["store"]
    url = f"http://127.0.0.1:{a.port}"
    inc = increments(goal)
    runlog = os.path.join(here, "runs.jsonl")
    mini = base.folds()[1]
    tag = goal

    done = [i for i, c in enumerate(CHECKPOINTS, 1) if os.path.exists(os.path.join(arch, f"{goal}-{c}.tgz"))]
    first = (max(done) + 1) if done else 1
    if first > len(CHECKPOINTS):
        print(f"{tag}: every checkpoint done")
        return
    if first == 1:
        if os.path.exists(runlog):
            raise SystemExit(f"{runlog} exists but no checkpoint is archived: start over by hand")
        print(f"{tag}: reset {store} from its pristine copy", flush=True)
        shutil.rmtree(store, ignore_errors=True)
        subprocess.run(["cp", "-cR", store + ".pristine", store], check=True)
    else:
        prev = os.path.join(arch, f"{goal}-{CHECKPOINTS[first - 2]}.tgz")
        print(f"{tag}: resume at {CHECKPOINTS[first - 1]}: restore {prev}", flush=True)
        shutil.rmtree(store, ignore_errors=True)
        subprocess.run(["tar", "-C", os.path.dirname(store), "-xzf", prev], check=True)
        keep_n = sum(len(inc[c]) for c in CHECKPOINTS[:first - 1])
        recorded = [json.loads(line) for line in open(runlog)] if os.path.exists(runlog) else []
        with open(runlog, "w") as f:   # a third recorded but not archived is recorded again on the restored store
            f.write("".join(json.dumps(r) + "\n" for r in recorded[:keep_n]))

    prev_map, prev_bodies = None, {}
    if first > 1:
        pdir = os.path.join(here, CHECKPOINTS[first - 2], "learned")
        prev_map = json.load(open(os.path.join(pdir, "map.json")))
        prev_bodies = {n: open(os.path.join(pdir, n.replace("/", "__") + ".md")).read()
                       for n in (prev_map.get("notes") or {})}

    for i in range(first, len(CHECKPOINTS) + 1):
        ck = CHECKPOINTS[i - 1]
        cdir = os.path.join(here, ck)
        served = os.path.join(cdir, "served")
        shutil.rmtree(served, ignore_errors=True)
        os.makedirs(served)

        # 1. record
        todo = inc[ck]
        print(f"{tag} {ck}: record {len(todo)} runs", flush=True)
        srv = serve(store, a.port, os.path.join(logs, f"serve-{ck}-record.log"), MEMSTORE_ADVICE_ROUTE="off")
        try:
            with open(runlog, "a") as f:
                for p in todo:
                    run_, rw = base.payload(trace_of(base, p["key"]))
                    d = digest(run_, rw)
                    if d != p["sha256"]:
                        raise SystemExit(f"{p['key']}: payload sha256 {d} isn't the pinned {p['sha256']}")
                    rid = post(url, "/runs", run_)["run_id"]
                    post(url, "/runs/reward", {"run_id": rid, **rw})
                    f.write(json.dumps({"key": p["key"], "task": p["task"], "checkpoint": ck, "run_id": rid,
                                        "reward": rw["reward"], "reason": rw["reason"],
                                        "trace_chars": len(run_["trace"]), "sha256": d}) + "\n")
                    f.flush()
        finally:
            srv.stop()

        # 2. learn
        ulog = os.path.join(logs, f"usage-learn-{ck}.jsonl")
        if os.path.exists(ulog):
            os.rename(ulog, ulog + f".aborted-{int(time.time())}")
        print(f"{tag} {ck}: learn", flush=True)
        budget(LEARN_PROJECTION, f"{tag} {ck} learn")
        mp = meter(a.meter, ulog)
        try:
            p = subprocess.run([BIN, "advice", "org", "--local", store, "--min-wrong", str(a.min_wrong)],
                               capture_output=True, text=True,
                               env=env(MEMSTORE_ADVICE="openrouter", MEMSTORE_ADVICE_MODEL=OPUS,
                                       MEMSTORE_ADVICE_KEY_FILE=KEY,
                                       MEMSTORE_ADVICE_URL=f"http://127.0.0.1:{a.meter}/api/v1"))
        finally:
            mp.stop()
        with open(os.path.join(logs, f"learn-{ck}.log"), "w") as f:
            f.write(p.stderr + p.stdout)
        if p.returncode != 0:
            raise SystemExit(f"{tag} {ck}: learn failed ({p.returncode}): {p.stderr[-800:]}")
        learned = json.loads([ln for ln in p.stdout.splitlines() if ln.startswith("{")][-1])
        spent, calls = usage(ulog)
        print(f"{tag} {ck}: {json.dumps(learned)} ${spent['cost']:.2f}", flush=True)

        # 3 + 4. export, route
        rlog = os.path.join(logs, f"usage-route-{ck}.jsonl")
        budget(ROUTE_PROJECTION, f"{tag} {ck} route")
        mp = meter(a.meter, rlog)
        slog = os.path.join(logs, f"serve-{ck}-route.log")
        srv = serve(store, a.port, slog, MEMSTORE_ADVICE_EVIDENCE="0", MEMSTORE_ADVICE_ROUTE="openrouter",
                    MEMSTORE_ADVICE_ROUTE_MODEL=HAIKU, MEMSTORE_ADVICE_ROUTE_KEY_FILE=KEY,
                    MEMSTORE_ADVICE_ROUTE_URL=f"http://127.0.0.1:{a.meter}/api/v1")
        try:
            m, bodies = export(url, os.path.join(cdir, "learned"))
            by_id = {json.loads(line)["run_id"]: json.loads(line) for line in open(runlog)}
            ch = changes(prev_map, prev_bodies, m, bodies, by_id, calls)
            routes = {}
            for t in mini:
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
                            f.write(json.dumps({"checkpoint": ck, "task": t, "named": said,
                                                "key": fixed[0] if fixed else None}) + "\n")
                        if fixed:
                            got = {"situation": fixed[0], "advice": fixed[1]}
                text = f"Situation: `{got['situation']}`\n\n{got['advice']}" if got.get("advice") else NO_ADVICE
                with open(os.path.join(served, f"{t}.md"), "w") as f:
                    f.write(text.rstrip() + "\n")
                routes[t] = {"situation": got.get("situation"), "ms": ms, "chars": len(text),
                             **({"repaired_from": said} if fixed else {}),
                             **({"unmatched": said} if said and not fixed else {})}
            with open(os.path.join(cdir, "routes.json"), "w") as f:
                json.dump(routes, f, indent=0, sort_keys=True)
                f.write("\n")
        finally:
            srv.stop()
            mp.stop()
        rspent, _ = usage(rlog)

        # 5. leak scan (the table's rule: a non-number match is redacted in its own question's file)
        lk = scan(base, served)

        recorded = [json.loads(line) for line in open(runlog)]
        summary = {"goal": goal, "checkpoint": ck, "runs": len(recorded),
                   "right": sum(r["reward"] > 0 for r in recorded), "runs_added": len(todo),
                   "learned": learned, "learn_cost": spent, "route_cost": rspent,
                   "routed": len(routes), "router_repaired": sum("repaired_from" in r for r in routes.values()),
                   "no_advice": sum(r["situation"] is None for r in routes.values()),
                   "leaks": {"redacted": sorted(lk["redacted"]), "numbers_left": len(lk["numbers_left"])}, **ch}
        with open(os.path.join(cdir, "learned.json"), "w") as f:
            json.dump(summary, f, indent=1)
            f.write("\n")
        cnt = {s: sum(v["status"] == s for v in ch["by_note"].values()) for s in ("new", "rewritten", "kept")}
        print(f"{tag} {ck}: {len(recorded)} runs, {ch['situations']} situations, {ch['notes']} notes {cnt}; "
              f"routed {len(routes)} (${rspent['cost']:.2f})", flush=True)

        # 6. archive
        out = os.path.join(arch, f"{goal}-{ck}.tgz")
        subprocess.run(["tar", "-C", os.path.dirname(store), "-czf", out + ".part", os.path.basename(store)],
                       check=True)
        os.rename(out + ".part", out)
        h = hashlib.sha256(open(out, "rb").read()).hexdigest()
        with open(os.path.join(logs, "archives.txt"), "a") as f:
            f.write(f"{h}  {out}\n")
        prev_map, prev_bodies = m, bodies
    print(f"{tag}: done", flush=True)


def served_dir(goal, point):
    """The served folder a point's notes are cut from: a learned checkpoint's own, or the table's (full)."""
    if point == "full":
        return os.path.join(base_dir(goal), "served-repaired")
    return os.path.join(HERE, goal, point, "served")


def notes_dir(goal, point):
    return os.path.join(HERE, goal, point, "notes")


def cut_note(sp, text):
    """(the notes-only file, the situation or None) for one served answer: split.py's rule, plus the one shape ORCA's
    answers never had: a note whose situation links no procedure (every neutral-goal note here), which memstore
    already prints with the note-only line (INTRO[NOTE]) and which is its own notes half, byte for byte."""
    head, _, rest = text.partition("\n\n")
    if (head.startswith("Situation: `") and rest.startswith(sp.INTRO[sp.NOTE] + "\n\n")
            and sp.CUT not in text and "\n" not in head):
        return text, head[len("Situation: `"):-1]
    note, _, parts = sp.split(text)
    return note, (parts["situation"] if note != sp.NO_ADVICE else None)


def notes(a):
    """Each point's served answers cut to the note alone (orca-bench/runs/ampup-split-1/split.py's rule): the text
    before the first `\\n## Procedure:`, introduced as memstore introduces a note with no procedures; a question
    routed to a situation with no note gets memstore's no-advice answer. A learned checkpoint is cut only once it is
    finished (its learned.json is written after routing and the leak scan)."""
    sp = split_module()
    out_all = []
    for point in POINTS:
        src = served_dir(a.goal, point)
        if not os.path.isdir(src) or (point != "full" and not os.path.exists(
                os.path.join(HERE, a.goal, point, "learned.json"))):
            print(json.dumps({"goal": a.goal, "point": point, "not ready": src}))
            continue
        out = notes_dir(a.goal, point)
        names = sorted(f for f in os.listdir(src) if f.endswith(".md"))
        os.makedirs(out, exist_ok=True)
        for n in set(os.listdir(out)) - set(names):
            os.remove(os.path.join(out, n))
        none, sits = 0, {}
        for n in names:
            note, sit = cut_note(sp, open(os.path.join(src, n)).read())
            if sit is None:
                none += 1
            else:
                sits[sit] = sits.get(sit, 0) + 1
            with open(os.path.join(out, n), "w") as f:
                f.write(note)
        row = {"goal": a.goal, "point": point, "files": len(names), "no_advice": none, "with_note": len(names) - none,
               "situations_served": sits}
        out_all.append(row)
        print(json.dumps(row))
    return out_all


def leakcheck(a):
    """Every point's notes folder (and k0's) checked again by the table's rule (advice_runs.py `leaks`): what is served
    is a cut of a scanned (and redacted) file, so only numbers may match. Writes leaks-notes.json."""
    base = load("goal")
    out = {}
    folders = [(f"{g}/{p}", notes_dir(g, p)) for g in GOALS for p in POINTS] + [("k0", os.path.join(HERE, "k0", "notes"))]
    for name, d in folders:
        hits, nums = {}, {}
        for f in sorted(os.listdir(d)):
            for h in base.leaks(f[:-3], open(os.path.join(d, f)).read()):
                (nums if base.NUMBER.match(h) else hits)[f[:-3]] = h
        out[name] = {"files": len(os.listdir(d)), "non_number": hits, "numbers_left": nums}
    with open(os.path.join(HERE, "leaks-notes.json"), "w") as f:
        json.dump(out, f, indent=1, sort_keys=True)
        f.write("\n")
    print(json.dumps({k: (len(v["non_number"]), len(v["numbers_left"])) for k, v in out.items()}))
    if any(v["non_number"] for v in out.values()):
        raise SystemExit("a non-number match in a served notes file")


def k0(a):
    """The 0-runs point: no run recorded, so no situation and no note; notes-only advice is memstore's no-advice
    answer for every question, whatever the goal."""
    base = load("goal")
    out = os.path.join(HERE, "k0", "notes")
    os.makedirs(out, exist_ok=True)
    for t in base.folds()[1]:
        with open(os.path.join(out, f"{t}.md"), "w") as f:
            f.write(NO_ADVICE + "\n")
    print(json.dumps({"point": "k0", "files": len(base.folds()[1])}))


WHEN = {"third1": "the first third (34) of the 101 dev practice runs",
        "third2": "the first two thirds (67) of the 101 dev practice runs",
        "full": "all 101 dev practice runs, learned at once (the table's batch-learned store, as it was served)"}


def wrap(text, width=118, indent="  "):
    out, cur = [], indent
    for w in text.split(" "):
        if len(cur) + len(w) + 1 > width and cur.strip():
            out.append(cur.rstrip())
            cur = indent
        cur += w + " "
    out.append(cur.rstrip())
    return out


def arm_yaml(name, src_arm, rel, sha, desc, note):
    """An arm spec: the table's AmpUp arm `src_arm` with its name, description and advice changed, nothing else."""
    text = open(os.path.join(ROOT, "evals", "arms", "longmemeval", f"{src_arm}.yaml")).read()
    lines, out, skip = text.split("\n"), [], False
    in_advice = False
    for ln in lines:
        if ln.startswith("name: "):
            out.append(f"name: {name}")
            continue
        if ln.startswith("description: >"):
            out.append("description: >")
            out += wrap(desc)
            skip = True
            continue
        if skip and ln.startswith("  "):
            continue
        skip = False
        if ln.startswith("advice:"):
            in_advice = True
            out += ["advice:", "  kind: files", f"  path: {rel}", f"  sha256: {sha}   # {note}"]
            continue
        if in_advice and (ln.startswith("  ") or ln.startswith("#")):
            continue
        in_advice = False
        if ln.startswith("# One file per mini question"):
            continue
        if ln.startswith("# (evals/advice/longmemeval/README.md). Pinned") or ln.startswith("# Until 2026-10-20 night"):
            continue
        out.append(ln)
    while out and not out[-1]:
        out.pop()
    return "\n".join(out) + "\n"


def arms(a):
    """evals/arms/longmemeval/ampup-<goal>-notes-<point>.yaml, and ampup-notes-k0.yaml: the table's AmpUp arm
    (ampup-goal, ampup-nogoal) with its advice folder and pin changed, nothing else."""
    sys.path.insert(0, ROOT)
    from evals import specs
    made = []
    todo = [(f"ampup-{g}-notes-{p}", f"ampup-{g}", notes_dir(g, p), g, p) for g in GOALS for p in POINTS]
    todo.append(("ampup-notes-k0", "ampup-goal", os.path.join(HERE, "k0", "notes"), None, "k0"))
    for name, src_arm, folder, goal, point in todo:
        rel = os.path.relpath(folder, ROOT)
        files = sorted(f for f in os.listdir(folder) if f.endswith(".md"))
        none = sum(open(os.path.join(folder, f)).read() == NO_ADVICE + "\n" for f in files)
        h = specs.content_hash(rel)
        if goal is None:
            desc = ("The 0-runs point of the AmpUp notes curve (evals/advice/longmemeval/ampup-curve-1, BRIEF-skills C): "
                    "the AmpUp arms' passage search, and the advice memstore's notes-only rule serves before any "
                    "practice run is recorded: no situation has a note, so every question is told \"No advice for "
                    "this kind of question.\", whatever the goal. Its search, budget and prompt are ampup-goal's.")
        else:
            gname = "the task goal `longmemeval`" if goal == "goal" else "the neutral goal `neutral`"
            desc = (f"{src_arm} with only the learned note (BRIEF-skills C, evals/advice/longmemeval/ampup-curve-1): "
                    f"the same passage search, budget and prompt, and the advice memstore d449757 routed each question "
                    f"to under {gname}, cut to the note alone (orca-bench/runs/ampup-split-1/split.py: the text before "
                    f"the first `## Procedure:`; a question routed to a situation with no note gets \"No advice for "
                    f"this kind of question.\"), after memstore learned from {WHEN[point]}"
                    + ("" if point == "full" else
                       ", one third at a time from the goal's pristine compiled store (Opus 5.5), routed by Haiku 5.5 "
                       "as the table's arms were, the router's shortened keys repaired, leak-scanned by the table's "
                       "rule") + ".")
        note = f"{len(files)} files, the 120 mini questions; {none} get no advice"
        text = arm_yaml(name, src_arm, rel, h, desc, note)
        with open(os.path.join(ROOT, "evals", "arms", "longmemeval", f"{name}.yaml"), "w") as f:
            f.write(text)
        made.append({"arm": name, "advice": rel, "sha256": h, "files": len(files), "no_advice": none})
        print(json.dumps(made[-1]))
    return made


def summary(a):
    rows = []
    for goal in GOALS:
        for ck in CHECKPOINTS:
            p = os.path.join(HERE, goal, ck, "learned.json")
            if os.path.exists(p):
                s = json.load(open(p))
                st = {x: sum(v["status"] == x for v in s["by_note"].values()) for x in ("new", "rewritten", "kept")}
                rows.append({"goal": goal, "checkpoint": ck, "runs": s["runs"], "right": s["right"],
                             "categories": s["categories"], "situations": s["situations"], "notes": s["notes"], **st,
                             "learn_cost": s["learn_cost"]["cost"], "route_cost": s["route_cost"]["cost"],
                             "no_advice_routes": s["no_advice"], "router_repaired": s["router_repaired"]})
    print(json.dumps(rows, indent=1))
    return rows


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("restore")
    r.add_argument("goal", choices=list(GOALS))
    r = sub.add_parser("run")
    r.add_argument("goal", choices=list(GOALS))
    r.add_argument("--port", type=int, required=True)
    r.add_argument("--meter", type=int, required=True)
    r.add_argument("--min-wrong", type=int, default=2)
    n = sub.add_parser("notes")
    n.add_argument("goal", choices=list(GOALS))
    sub.add_parser("k0")
    sub.add_parser("leakcheck")
    sub.add_parser("arms")
    sub.add_parser("summary")
    a = ap.parse_args()
    {"restore": restore, "run": run, "notes": notes, "k0": k0, "leakcheck": leakcheck, "arms": arms,
     "summary": summary}[a.cmd](a)


if __name__ == "__main__":
    main()
