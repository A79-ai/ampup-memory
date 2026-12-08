#!/usr/bin/env python3
"""ORCA's AmpUp notes learned incrementally: one learn day at a time, a checkpoint after each (BRIEF-skills B).

The table's arms (ampup-{goal,nogoal}-1) learned each fold's advice once, from all of its practice runs. Here each
fold's store starts from the same compiled store (the pristine archive: no runs, no notes) and gets its practice runs
one learn day at a time, in day order, with memstore d449757's `memstore advice` (Opus 5.5) after each day. `learn`
keeps what it learned before (crate::advice::learn): it sorts only runs it hasn't sorted, links again only when the
situations or skills changed, and rewrites a note only when its context changed or it has 5 new runs or 2 new wrong
ones since it was written (MEMSTORE_ADVICE_NOTE_MIN_NEW, default 5; NOTE_MIN_WRONG 2).

After each day (a checkpoint), for one (goal, fold):
1. **record** the day's practice runs: exactly the payloads the table's arm recorded (its advice_runs.py `payload`),
   each one's sha256 checked against the arm's `runs/fold<k>.jsonl`, one run and one reward at a time (d449757 has
   no batched POST /runs), on a server that calls no model;
2. **learn**: `memstore advice org --local` with Opus 5.5 through OpenRouter, through a meter that logs each call's
   cost and kind (sort, link, or the note it wrote: tools/meter.py);
3. **export** the map, the index and every note (`<goal>/day<i>/learned/fold<k>/`), and what changed since the last
   checkpoint: which notes are new, rewritten or kept byte for byte (`<goal>/day<i>/learned/fold<k>.json`);
4. **route** the fold's scored mini tasks as the table's arms were routed: POST /advice with the task's question,
   Haiku 5.5 through OpenRouter, MEMSTORE_ADVICE_EVIDENCE=0, the router's shortened keys repaired
   (evals/advice/route_repair.py); the answer, as get_advice prints it, to `<goal>/day<i>/served/<task>.md`;
5. **archive** the store (scratch), its sha256 in `<goal>/logs/archives.txt`.

    python3 curve.py run <goal|nogoal> <fold> --store $AMPUP_BENCH_HOME/sc/<name> --port 9701 --meter 9711
    python3 curve.py notes <goal|nogoal>        # each checkpoint's served answers cut to the note alone
    python3 curve.py summary                    # notes, situations, cost per increment

`--store` names a relocated store whose `<store>.pristine` (the compiled store, relocated: evals/advice/relocate_store.py)
it starts from. A (goal, fold) that is part done resumes at the first day without an archive; a finished day is never
redone.
"""
import argparse
import glob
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
import tomllib
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, os.path.join(ROOT, "evals", "advice"))
import route_repair as RR  # noqa: E402

BENCH_HOME = os.environ.get("AMPUP_BENCH_HOME", "/var/tmp/ampup-bench")
CHECKOUTS = os.environ.get("AMPUP_BENCH_CHECKOUTS", os.path.expanduser("~/bench-checkouts"))
# the published curve ran engine d449757; any ampup-memory binary with `advice org --local` works
BIN = os.environ.get("MEMSTORE_BIN") or shutil.which("ampup-memory") or "ampup-memory"
KEY = os.environ.get("OPENROUTER_KEY_FILE", os.path.join(BENCH_HOME, "openrouter.key"))
TASKS = os.path.join(CHECKOUTS, "orca-bench", "tasks", "orca-bench")
SCRATCH = os.path.join(BENCH_HOME, "exp", "skills-curve")
MINI = os.path.join(ROOT, "evals", "splits", "orca-bench", "mini.txt")
GOALS = {"goal": "ampup-goal-1", "nogoal": "ampup-nogoal-1"}
NO_ADVICE = "No advice for this kind of question."
OPUS = "anthropic/claude-opus-5.5"
HAIKU = "anthropic/claude-haiku-5.5"
OFF = {"MEMSTORE_EMBED": "local", "MEMSTORE_EXTRACT": "off", "MEMSTORE_COMPILE": "off",
       "MEMSTORE_ADVICE_LEARN": "off", "MEMSTORE_JUDGE": "off",
       "MEMSTORE_RUNS_PER_DAY": "100000", "MEMSTORE_LOG_PER_DAY": "100000"}
KEYLIKE = re.compile(r"(_API_KEY|_KEY|_TOKEN)$|SECRET|PASSWORD")


FLOOR = 40.0          # the run's budget rule: no paid step that would leave the shared key under $40
LEARN_PROJECTION = 4.0   # a learn day's most (Opus; day 1 cost $0.9)
ROUTE_PROJECTION = 0.5   # a checkpoint's routing (Haiku, 63-69 tasks)


def budget(projection, what):
    """The key's limit_remaining (GET /api/v1/key; the key is never printed) before a paid step: stop if the step's
    projection would leave under FLOOR."""
    k = open(KEY).read().strip()
    req = urllib.request.Request("https://openrouter.ai/api/v1/key", headers={"Authorization": "Bearer " + k})
    left = json.load(urllib.request.urlopen(req, timeout=30))["data"]["limit_remaining"]
    print(f"{what}: OpenRouter limit_remaining ${left:.2f}, projection ${projection:.2f}", flush=True)
    if left is not None and left - projection < FLOOR:
        raise SystemExit(f"{what}: ${left:.2f} left - ${projection:.2f} < ${FLOOR:.0f}: stopped")


def env(**extra):
    """The environment every memstore step runs in: no key of the shell's, models off unless named."""
    e = {k: v for k, v in os.environ.items() if not KEYLIKE.search(k) and not k.startswith("MEMSTORE_")}
    e.update(OFF)
    e.update(extra)
    return e


def load(goal):
    """The table arm's advice_runs.py (payload, question): its own module, reading its own split and logs."""
    path = os.path.join(ROOT, "orca-bench", "runs", GOALS[goal], "advice_runs.py")
    spec = importlib.util.spec_from_file_location(f"advice_runs_{goal}", path)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def base_dir(goal):
    return os.path.join(ROOT, "orca-bench", "runs", GOALS[goal])


def task_day(task):
    with open(os.path.join(TASKS, task, "task.toml"), "rb") as f:
        return tomllib.load(f)["metadata"]["qid"].split("-")[0]


def fold_days(goal, k):
    return json.load(open(os.path.join(base_dir(goal), "split", "summary.json")))["days"][str(k)]


def learn_ids(goal, k):
    return [l.strip() for l in open(os.path.join(base_dir(goal), "split", f"fold{k}_learn.txt")) if l.strip()]


def mini_ids(goal, k):
    """The mini tasks this fold's store routes (split/folds.json: each scored task's advice fold)."""
    folds = json.load(open(os.path.join(base_dir(goal), "split", "folds.json")))
    mini = [l.strip() for l in open(MINI) if l.strip() and not l.startswith("#")]
    return [t for t in mini if folds[t] == k]


def pinned(goal, k):
    return {json.loads(l)["task"]: json.loads(l) for l in open(os.path.join(base_dir(goal), "runs", f"fold{k}.jsonl"))}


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


def tool(url, name, args):
    got = post(url, "/mcp", {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                             "params": {"name": name, "arguments": args}})
    if "error" in got:
        raise SystemExit(f"{name}: {got['error']}")
    return "".join(c.get("text", "") for c in got["result"].get("content") or [])


def export(url, out):
    """The map, the index and every note the map holds, as get_episode prints them (each file keeps its
    `<key> (version of <day>)` line)."""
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
        if c.get("kind") == "note":
            k = label_key(c.get("situation"), set(m.get("notes") or {}) | set((prev_map or {}).get("notes") or {}))
            cost.setdefault(k, 0.0)
            cost[k] += c.get("cost") or 0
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
    days = fold_days(goal, k)
    learn = learn_ids(goal, k)
    pins = pinned(goal, k)
    if set(pins) != set(learn):
        raise SystemExit(f"fold {k}: the pinned runs aren't the fold's learn set")
    trials = base._trials()
    runlog = os.path.join(here, "runs", f"fold{k}.jsonl")
    tag = f"{goal} fold {k}"

    done = [i for i in range(1, len(days) + 1) if os.path.exists(os.path.join(arch, f"{goal}-fold{k}-day{i}.tgz"))]
    first = (max(done) + 1) if done else 1
    if first > len(days):
        print(f"{tag}: every day done")
        return
    if first == 1:
        if os.path.exists(runlog):
            raise SystemExit(f"{runlog} exists but no day is archived: start over by hand")
        print(f"{tag}: reset {store} from its pristine copy", flush=True)
        shutil.rmtree(store, ignore_errors=True)
        subprocess.run(["cp", "-cR", store + ".pristine", store], check=True)
    else:
        # the store as the last finished day left it
        prev = os.path.join(arch, f"{goal}-fold{k}-day{first - 1}.tgz")
        print(f"{tag}: resume at day {first}: restore {prev}", flush=True)
        shutil.rmtree(store, ignore_errors=True)
        subprocess.run(["tar", "-C", os.path.dirname(store), "-xzf", prev], check=True)
        recorded = [json.loads(l) for l in open(runlog)] if os.path.exists(runlog) else []
        keep = [r for r in recorded if days.index(r["day"]) < first - 1]
        with open(runlog, "w") as f:   # a day recorded but not archived is recorded again on the restored store
            f.write("".join(json.dumps(r) + "\n" for r in keep))

    prev_map, prev_bodies = None, {}
    if first > 1:
        pdir = os.path.join(here, f"day{first - 1}", "learned", f"fold{k}")
        prev_map = json.load(open(os.path.join(pdir, "map.json")))
        prev_bodies = {n: open(os.path.join(pdir, n.replace("/", "__") + ".md")).read()
                       for n in (prev_map.get("notes") or {})}

    for i in range(first, len(days) + 1):
        day = days[i - 1]
        ddir = os.path.join(here, f"day{i}")
        os.makedirs(os.path.join(ddir, "served"), exist_ok=True)
        os.makedirs(os.path.join(ddir, "learned"), exist_ok=True)

        # 1. record
        todo = [t for t in learn if task_day(t) == day]
        print(f"{tag} day {i} ({day}): record {len(todo)} runs", flush=True)
        srv = serve(store, a.port, os.path.join(logs, f"serve-fold{k}-day{i}-record.log"), MEMSTORE_ADVICE_ROUTE="off")
        try:
            with open(runlog, "a") as f:
                for t in todo:
                    run_, rw = base.payload(TASKS, t, trials[t])
                    digest = hashlib.sha256(json.dumps([run_, rw], sort_keys=True).encode()).hexdigest()
                    if digest != pins[t]["sha256"]:
                        raise SystemExit(f"{t}: payload sha256 {digest} isn't the pinned {pins[t]['sha256']}")
                    rid = post(url, "/runs", run_)["run_id"]
                    post(url, "/runs/reward", {"run_id": rid, **rw})
                    f.write(json.dumps({"task": t, "day": day, "run_id": rid, "reward": rw["reward"],
                                        "reason": rw["reason"], "trace_chars": len(run_["trace"]),
                                        "sha256": digest}) + "\n")
                    f.flush()
        finally:
            srv.stop()

        # 2. learn
        ulog = os.path.join(logs, f"usage-learn-fold{k}-day{i}.jsonl")
        if os.path.exists(ulog):
            os.rename(ulog, ulog + f".aborted-{int(time.time())}")
        print(f"{tag} day {i}: learn", flush=True)
        budget(LEARN_PROJECTION, f"{tag} day {i} learn")
        mp = meter(a.meter, ulog)
        try:
            p = subprocess.run([BIN, "advice", "org", "--local", store], capture_output=True, text=True,
                               env=env(MEMSTORE_ADVICE="openrouter", MEMSTORE_ADVICE_MODEL=OPUS,
                                       MEMSTORE_ADVICE_KEY_FILE=KEY,
                                       MEMSTORE_ADVICE_URL=f"http://127.0.0.1:{a.meter}/api/v1"))
        finally:
            mp.stop()
        with open(os.path.join(logs, f"learn-fold{k}-day{i}.log"), "w") as f:
            f.write(p.stderr + p.stdout)
        if p.returncode != 0:
            raise SystemExit(f"{tag} day {i}: learn failed ({p.returncode}): {p.stderr[-800:]}")
        learned = json.loads([l for l in p.stdout.splitlines() if l.startswith("{")][-1])
        spent, calls = usage(ulog)
        print(f"{tag} day {i}: {json.dumps(learned)} ${spent['cost']:.2f}", flush=True)

        # 3 + 4. export, route
        rlog = os.path.join(logs, f"usage-route-fold{k}-day{i}.jsonl")
        budget(ROUTE_PROJECTION, f"{tag} day {i} route")
        mp = meter(a.meter, rlog)
        slog = os.path.join(logs, f"serve-fold{k}-day{i}-route.log")
        srv = serve(store, a.port, slog, MEMSTORE_ADVICE_EVIDENCE="0", MEMSTORE_ADVICE_ROUTE="openrouter",
                    MEMSTORE_ADVICE_ROUTE_MODEL=HAIKU, MEMSTORE_ADVICE_ROUTE_KEY_FILE=KEY,
                    MEMSTORE_ADVICE_ROUTE_URL=f"http://127.0.0.1:{a.meter}/api/v1")
        try:
            m, bodies = export(url, os.path.join(ddir, "learned", f"fold{k}"))
            by_id = {json.loads(l)["run_id"]: json.loads(l) for l in open(runlog)}
            ch = changes(prev_map, prev_bodies, m, bodies, by_id, calls)
            routes = {}
            for t in mini_ids(goal, k):
                at = os.path.getsize(slog)
                t0 = time.time()
                got = post(url, "/advice", {"question": base.question(TASKS, t)})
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
                text = f"Situation: `{got['situation']}`\n\n{got['advice']}" if got.get("advice") else NO_ADVICE
                with open(os.path.join(ddir, "served", f"{t}.md"), "w") as f:
                    f.write(text.rstrip() + "\n")
                routes[t] = {"fold": k, "situation": got.get("situation"), "ms": ms,
                             **({"repaired_from": said} if fixed else {}), **({"unmatched": said} if said and not fixed else {})}
            with open(os.path.join(ddir, f"routes-fold{k}.json"), "w") as f:
                json.dump(routes, f, indent=0, sort_keys=True)
                f.write("\n")
        finally:
            srv.stop()
            mp.stop()
        rspent, _ = usage(rlog)
        counted = len(open(runlog).readlines())
        right = sum(json.loads(l)["reward"] > 0 for l in open(runlog))
        summary = {"goal": goal, "fold": k, "day": i, "learn_day": day, "runs": counted, "right": right,
                   "runs_today": len(todo), "learned": learned, "learn_cost": spent, "route_cost": rspent,
                   **ch}
        with open(os.path.join(ddir, "learned", f"fold{k}.json"), "w") as f:
            json.dump(summary, f, indent=1)
            f.write("\n")
        st = {s: sum(v["status"] == s for v in ch["by_note"].values()) for s in ("new", "rewritten", "kept")}
        print(f"{tag} day {i}: {counted} runs, {ch['situations']} situations, {ch['notes']} notes {st}; "
              f"routed {len(routes)} (${rspent['cost']:.2f})", flush=True)

        # 5. archive
        out = os.path.join(arch, f"{goal}-fold{k}-day{i}.tgz")
        subprocess.run(["tar", "-C", os.path.dirname(store), "-czf", out + ".part", os.path.basename(store)],
                       check=True)
        os.rename(out + ".part", out)
        h = hashlib.sha256(open(out, "rb").read()).hexdigest()
        with open(os.path.join(logs, "archives.txt"), "a") as f:
            f.write(f"{h}  {out}\n")
        prev_map, prev_bodies = m, bodies
    print(f"{tag}: done", flush=True)


PLACEHOLDERS = [(re.compile(r"^\d\d:\d\d UTC$"), "HH:MM UTC"), (re.compile(r"^\d{4}-\d\d-\d\dT\d\d:\d\d$"),
                 "YYYY-MM-DDTHH:MM"), (re.compile(r"^\d{4}-\d\d-\d\d \d\d:\d\d$"), "YYYY-MM-DD HH:MM"),
                (re.compile(r"^\d\d:\d\d:\d\d$"), "HH:MM:SS")]


def _leak_scan():
    spec = importlib.util.spec_from_file_location("leak_scan", os.path.join(ROOT, "evals", "advice", "leak_scan.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def mask(text, strings):
    """`text` with each of the task's own root-cause time strings (evals/advice/leak_scan.py orca_strings) replaced by
    its format's placeholder ("18:50 UTC" -> "HH:MM UTC"), and what was replaced. A served note can quote a time seen in
    its practice runs (other days) that equals a scored task's answer time; the store held no run of the task's day,
    but the agent would still read its answer's time, so it is masked."""
    hits = {}
    for s in sorted(strings, key=len, reverse=True):
        if s in text:
            ph = next(p for r, p in PLACEHOLDERS if r.match(s))
            hits[s] = text.count(s)
            text = text.replace(s, ph)
    return text, hits


def notes(a):
    """Each checkpoint's served answers cut to the note alone (orca-bench/runs/ampup-split-1/split.py's rule), with
    any of the task's own answer times masked (`mask`; logged in <goal>/logs/masked.json)."""
    spec = importlib.util.spec_from_file_location("ampup_split", os.path.join(ROOT, "orca-bench", "runs",
                                                                              "ampup-split-1", "split.py"))
    sp = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(sp)
    ls = _leak_scan()
    masked = []
    for i in (1, 2, 3):
        src = os.path.join(HERE, a.goal, f"day{i}", "served")
        out = os.path.join(HERE, a.goal, f"day{i}", "notes")
        names = sorted(f for f in os.listdir(src) if f.endswith(".md"))
        os.makedirs(out, exist_ok=True)
        for n in set(os.listdir(out)) - set(names):
            os.remove(os.path.join(out, n))
        none = 0
        for n in names:
            note, _, _ = sp.split(open(os.path.join(src, n)).read())
            none += note == sp.NO_ADVICE
            note, hits = mask(note, ls.orca_strings(TASKS, n[:-3]))
            if hits:
                masked.append({"day": i, "task": n[:-3], "masked": hits})
            with open(os.path.join(out, n), "w") as f:
                f.write(note)
        print(json.dumps({"goal": a.goal, "day": i, "files": len(names), "no_advice": none,
                          "masked_files": sum(m["day"] == i for m in masked)}))
    with open(os.path.join(HERE, a.goal, "logs", "masked.json"), "w") as f:
        json.dump(masked, f, indent=1)
        f.write("\n")


# Each ORCA gateway has a port of its own. The session 2026-10-22-mini-orca-skills-curve ran with goal days 1-3 on
# 8779-8781 and no goal days 1-3 on 8782-8784 (its manifests record them); afterwards goal day 1, goal day 3 and no
# goal day 1 moved to 8785-8787, because openviking-learned and the two noreason arms had taken 8779, 8781 and 8782.
PORTS = {("goal", 1): 8785, ("goal", 2): 8780, ("goal", 3): 8786,
         ("nogoal", 1): 8787, ("nogoal", 2): 8783, ("nogoal", 3): 8784}
WHEN = {1: "the first learn day", 2: "the first two learn days", 3: "all three learn days"}


def arms(a):
    """evals/arms/orca-bench/ampup-<goal>-notes-day<i>.yaml: the table's notes arm (ampup-<goal>-notes) with its
    advice folder, pin, port and bins changed, nothing else."""
    sys.path.insert(0, ROOT)
    from evals import specs
    for (goal, i), port in PORTS.items():
        name = f"ampup-{goal}-notes-day{i}"
        src = os.path.join(ROOT, "evals", "arms", "orca-bench", f"ampup-{goal}-notes.yaml")
        rel = os.path.relpath(os.path.join(HERE, goal, f"day{i}", "notes"), ROOT)
        files = [f for f in os.listdir(os.path.join(ROOT, rel)) if f.endswith(".md")]
        none = sum(open(os.path.join(ROOT, rel, f)).read() == NO_ADVICE + "\n" for f in files)
        h = specs.content_hash(rel)
        text = open(src).read()
        desc = (f"ampup-{goal}-notes at an earlier point of experience (BRIEF-skills B): the same passage search and "
                f"the same notes-only rule, but the notes are memstore d449757's after it learned, one day at a time, "
                f"from {WHEN[i]} of each fold's practice runs (orca-bench/runs/ampup-curve-1: the {'oncall' if goal == 'goal' else 'neutral'} "
                f"goal's pristine compiled store, the table's practice-run payloads, `memstore advice` after each day), "
                f"routed by Haiku 5.5 as the table's arms were, the router's shortened keys repaired, and cut to the "
                f"note by orca-bench/runs/ampup-split-1/split.py, a root-cause time of the task's own that a note quotes "
                f"masked (curve.py mask). A task routed to a situation with no note, or to a procedure, gets no advice.")
        lines = text.split("\n")
        out, skip = [], False
        for ln in lines:
            if ln.startswith("name: "):
                out.append(f"name: {name}")
            elif ln.startswith("description: >"):
                out.append("description: >")
                words, cur = desc.split(" "), "  "
                for w in words:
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
                    ln = re.sub(r"port: \d+", f"port: {port}", ln)
                elif ln.startswith("  bin: "):
                    ln = f"  bin: {os.path.relpath(os.path.join(HERE, 'kb', 'bin-' + name), ROOT)}"
                elif ln.startswith("  path: "):
                    ln = f"  path: {rel}"
                elif ln.startswith("  sha256: "):
                    ln = (f"  sha256: {h}   # {len(files)} files, the 132 mini tasks; {none} get no advice")
                out.append(ln)
        dst = os.path.join(ROOT, "evals", "arms", "orca-bench", f"{name}.yaml")
        with open(dst, "w") as f:
            f.write("\n".join(out))
        print(json.dumps({"arm": name, "advice": rel, "sha256": h, "files": len(files), "no_advice": none}))


def summary(a):
    rows = []
    for goal in GOALS:
        for i in (1, 2, 3):
            for k in (1, 2):
                p = os.path.join(HERE, goal, f"day{i}", "learned", f"fold{k}.json")
                if os.path.exists(p):
                    s = json.load(open(p))
                    st = {x: sum(v["status"] == x for v in s["by_note"].values()) for x in ("new", "rewritten", "kept")}
                    rows.append({"goal": goal, "day": i, "fold": k, "runs": s["runs"], "right": s["right"],
                                 "situations": s["situations"], "notes": s["notes"], **st,
                                 "learn_cost": s["learn_cost"]["cost"], "route_cost": s["route_cost"]["cost"]})
    print(json.dumps(rows, indent=1))


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("goal", choices=list(GOALS))
    r.add_argument("fold", type=int, choices=(1, 2))
    r.add_argument("--store", required=True)
    r.add_argument("--port", type=int, required=True)
    r.add_argument("--meter", type=int, required=True)
    n = sub.add_parser("notes")
    n.add_argument("goal", choices=list(GOALS))
    sub.add_parser("summary")
    sub.add_parser("arms")
    a = ap.parse_args()
    {"run": run, "notes": notes, "summary": summary, "arms": arms}[a.cmd](a)


if __name__ == "__main__":
    main()
