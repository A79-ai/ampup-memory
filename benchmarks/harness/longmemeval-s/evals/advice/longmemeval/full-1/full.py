#!/usr/bin/env python3
"""LongMemEval's learned arms at full size: what the mini's arms served, for all 399 sealed questions (BRIEF-full.md).

The mini's AmpUp and OpenViking-learned arms serve a file per mini question (120). At full size every sealed question
needs one, so the 279 sealed questions outside the mini get theirs here, made exactly as the mini's were, and the
mini's 120 files are copied byte for byte (never made again):

- **AmpUp notes** (`ampup-goal-notes`, `ampup-nogoal-notes`: the curve session's `*-notes-full` arms). The mini's
  notes are cut from `ampup-<goal>-1/served-repaired`, what memstore d449757 routed each mini question to on the
  goal's batch-learned store (all 101 dev practice runs, learned once). Here that same store, from its archive
  (`$AMPUP_BENCH_HOME/lme/lib-<lib>.fold1.tgz`, sha256 checked), relocated to a path of its own
  (evals/advice/relocate_store.py), routes each new question: POST /advice with the question's text, Haiku 5.5,
  MEMSTORE_ADVICE_EVIDENCE=0, the router's shortened keys repaired inline (evals/advice/route_repair.py), as the
  curve's driver routed (ampup-curve-1/curve.py). No learning and no compiling: the store is as it was archived.
  Routing goes through `claude -p` (evals/claude_shim.py, the same model by OpenRouter's name) instead of OpenRouter.
  Then the table's leak scan (advice_runs.py `scan --redact`, run as it is on the new questions' files) and the
  notes-only cut (curve.py `cut_note`, orca-bench/runs/ampup-split-1/split.py's rule).
- **k0** (`ampup-notes-k0`): memstore's no-advice answer for every question.
- **OpenViking-learned** (`openviking-learned`): each new question's experiences, ranked by OpenViking's `find` over
  the learned build's account with the question's text, the best whole ones within the same budget, leak-scanned:
  openviking_learned_tau2_lme.py `render`'s steps, for the new questions only (a re-render reorders near-ties).

Every scored question is a sealed test question, none is a dev question (the practice runs), so nothing served was
learned from a scored question's own run (`check`).

    python3 full.py restore goal|nogoal                 # the batch-learned store, sha-checked, relocated
    python3 full.py route goal|nogoal --port 9911 --shim http://127.0.0.1:9940/api/v1
    python3 full.py notes goal|nogoal                   # the mini's 120 notes + the new ones, cut
    python3 full.py k0
    python3 full.py learned --ws <the learned build's ws> --port 9912      # OpenViking-learned's 279 new files
    python3 full.py check                               # cross-fit, mini files byte-identical, leaks, pins
    python3 full.py contexts <arm>                      # each mini question's context == the mini trace's
"""
import argparse
import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
LME = os.path.dirname(HERE)
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", ".."))
sys.path.insert(0, ROOT)
BENCH_HOME = os.environ.get("AMPUP_BENCH_HOME", "/var/tmp/ampup-bench")
SCRATCH = os.path.join(BENCH_HOME, "exp", "full-lme")
LINK = os.path.join(BENCH_HOME, "flm")   # -> SCRATCH/stores/advice: a short root, so a relocated path matches in length
ARCHIVES = os.path.join(BENCH_HOME, "lme")
GOALS = {   # the goal's mini advice folder, its batch-learned store's archive (ampup-<goal>-1/logs/archives.txt)
    "goal": {"dir": "ampup-goal-1", "lib": "lib-longmemeval",
             "fold1_sha256": "bb5105c7d7a399d15760b3506ec55c541609e767fc0f73793024f78222fe8a0d"},
    "nogoal": {"dir": "ampup-nogoal-1", "lib": "lib-neutral",
               "fold1_sha256": "fadd29341e06b72c1155dfc269d765787bf693ca66b83ee72d2bf9c6a8c5c158"},
}
HAIKU = "anthropic/claude-haiku-5.5"
LEARNED_SERVED = os.path.join(ROOT, "evals", "builds", "longmemeval", "learned")


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


C = _load("lme_curve", os.path.join(LME, "ampup-curve-1", "curve.py"))   # serve, post, cut_note, split, RR, RS


def ids(path):
    with open(os.path.join(ROOT, path)) as f:
        return [line.strip() for line in f if line.strip()]


def test_ids():
    return ids("data/longmemeval/test.txt")


def mini_ids():
    return ids("evals/splits/longmemeval/mini.txt")


def new_ids():
    """The sealed questions outside the mini, sorted."""
    mini = set(mini_ids())
    return sorted(t for t in test_ids() if t not in mini)


def gdir(goal):
    return os.path.join(HERE, goal)


def stores():
    p = os.path.join(SCRATCH, "stores.json")
    return json.load(open(p)) if os.path.exists(p) else {}


def advice_module(goal):
    """The mini arm's own advice_runs.py (question, leaks, scan), its own module."""
    return _load(f"advice_runs_full_{goal}", os.path.join(LME, GOALS[goal]["dir"], "advice_runs.py"))


def restore(a):
    """The goal's batch-learned store from its archive (sha256 checked), relocated under LINK. Never learned again."""
    g = GOALS[a.goal]
    arch = os.path.join(ARCHIVES, f"{g['lib']}.fold1.tgz")
    h = hashlib.sha256(open(arch, "rb").read()).hexdigest()
    if h != g["fold1_sha256"]:
        raise SystemExit(f"{arch}: sha256 {h}, not the pinned {g['fold1_sha256']}")
    if not os.path.islink(LINK):
        os.makedirs(os.path.join(SCRATCH, "stores", "advice"), exist_ok=True)
        os.symlink(os.path.join(SCRATCH, "stores", "advice"), LINK)
    tmp = os.path.join(SCRATCH, "extract", a.goal)
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    subprocess.run(["tar", "-C", tmp, "-xzf", arch], check=True)
    src = os.path.join(tmp, g["lib"])
    dest = C.RS.suggest(src, f"lme-{a.goal}-full", LINK)
    out = C.RS.relocate(src, dest, move=True)
    shutil.rmtree(tmp, ignore_errors=True)
    s = stores()
    s[a.goal] = {"store": out, "archive": arch, "archive_sha256": h}
    with open(os.path.join(SCRATCH, "stores.json"), "w") as f:
        json.dump(s, f, indent=1)
    print(json.dumps(s[a.goal]))


FAILED = ("router failed", "429", "503", "usage limit", "error sending request", "timed out")


def route(a):
    """Each new question routed on the goal's batch-learned store, as curve.py routed the mini's (inline repair); a
    router call that failed (the shim's 429, or any error the server logs) stops the step without writing the file, so
    a run again carries on. Then the table's leak scan on the new questions' files."""
    goal = a.goal
    base = advice_module(goal)
    st = stores().get(goal)
    if not st:
        raise SystemExit(f"no restored store for {goal}: python3 full.py restore {goal}")
    here = gdir(goal)
    served = os.path.join(here, "served")
    logs = os.path.join(SCRATCH, "logs", f"route-{goal}")
    os.makedirs(served, exist_ok=True)
    os.makedirs(logs, exist_ok=True)
    idx = os.path.join(here, "routes.json")
    routes = json.load(open(idx)) if os.path.exists(idx) else {}
    todo = [t for t in new_ids() if t not in routes]
    print(f"{goal}: {len(todo)} of {len(new_ids())} new questions to route", flush=True)
    keyfile = os.path.join(SCRATCH, "shim", "no-key")   # the shim needs no key: this one reaches no provider
    with open(keyfile, "w") as f:
        f.write("claude-shim\n")
    url = f"http://127.0.0.1:{a.port}"
    slog = os.path.join(logs, "serve.log")
    srv = C.serve(st["store"], a.port, slog, MEMSTORE_ADVICE_EVIDENCE="0", MEMSTORE_ADVICE_ROUTE="openrouter",
                  MEMSTORE_ADVICE_ROUTE_MODEL=HAIKU, MEMSTORE_ADVICE_ROUTE_KEY_FILE=keyfile,
                  MEMSTORE_ADVICE_ROUTE_URL=a.shim)
    try:
        for i, t in enumerate(todo):
            at = os.path.getsize(slog)
            t0 = time.time()
            got = C.post(url, "/advice", {"question": base.question(t)})
            ms = round(1000 * (time.time() - t0))
            with open(slog, errors="replace") as f:
                f.seek(at)
                said_lines = f.read()
            said, fixed = None, None
            if not got.get("advice"):
                said = C.RR.named_since(slog, at)
                bad = [ln for ln in said_lines.splitlines() if any(x in ln.lower() for x in FAILED)]
                if said is None and bad:
                    raise SystemExit(f"{goal} {t}: the router call failed (run again later): {bad[-1][:300]}")
                if said is not None:
                    fixed = C.RR.repair(C.RR.Memstore(url), said)
                    with open(os.path.join(here, "router-repairs.jsonl"), "a") as f:
                        f.write(json.dumps({"task": t, "named": said, "key": fixed[0] if fixed else None}) + "\n")
                    if fixed:
                        got = {"situation": fixed[0], "advice": fixed[1]}
            text = f"Situation: `{got['situation']}`\n\n{got['advice']}" if got.get("advice") else C.NO_ADVICE
            with open(os.path.join(served, f"{t}.md"), "w") as f:
                f.write(text.rstrip() + "\n")
            routes[t] = {"situation": got.get("situation"), "ms": ms, "chars": len(text),
                         **({"repaired_from": said} if fixed else {}),
                         **({"unmatched": said} if said and not fixed else {})}
            with open(idx, "w") as f:
                json.dump(routes, f, indent=0, sort_keys=True)
                f.write("\n")
            if (i + 1) % 20 == 0:
                print(f"{goal}: routed {i + 1}/{len(todo)}", flush=True)
    finally:
        srv.stop()
    # the table's leak rule (advice_runs.py scan --redact), run as it is over the new questions' served files
    new = new_ids()
    if all(os.path.exists(os.path.join(served, f"{t}.md")) for t in new):
        base.SERVED, base.HERE = served, here
        base.folds = lambda: {1: new}
        rc = base.scan(argparse.Namespace(redact=True))
        if rc:
            raise SystemExit(f"{served}: a leak was left")
    print(json.dumps({"goal": goal, "routed": len(routes), "no_advice": sum(r["situation"] is None for r in routes.values()),
                      "repaired": sum("repaired_from" in r for r in routes.values())}))


def notes(a):
    """notes/: the mini's 120 notes as the curve session served them (ampup-curve-1/<goal>/full/notes, byte for byte),
    and each new question's served answer cut to its note (curve.py cut_note)."""
    goal = a.goal
    sp = C.split_module()
    here = gdir(goal)
    if not os.path.exists(os.path.join(here, "leaks.json")):
        raise SystemExit(f"{goal}: route (and its leak scan) isn't finished")
    out = os.path.join(here, "notes")
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    mini_src = C.notes_dir(goal, "full")
    for t in mini_ids():
        shutil.copyfile(os.path.join(mini_src, f"{t}.md"), os.path.join(out, f"{t}.md"))
    none, sits = 0, {}
    for t in new_ids():
        note, sit = C.cut_note(sp, open(os.path.join(here, "served", f"{t}.md")).read())
        if sit is None:
            none += 1
        else:
            sits[sit] = sits.get(sit, 0) + 1
        with open(os.path.join(out, f"{t}.md"), "w") as f:
            f.write(note)
    from evals import specs
    row = {"goal": goal, "files": len(os.listdir(out)), "new": len(new_ids()), "new_no_advice": none,
           "new_situations_served": sits, "sha256": specs.content_hash(os.path.relpath(out, ROOT))}
    print(json.dumps(row))
    return row


def k0(a):
    out = os.path.join(HERE, "k0", "notes")
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    for t in test_ids():
        with open(os.path.join(out, f"{t}.md"), "w") as f:
            f.write(C.NO_ADVICE + "\n")
    from evals import specs
    print(json.dumps({"point": "k0", "files": len(test_ids()), "sha256": specs.content_hash(os.path.relpath(out, ROOT))}))


def learned(a):
    """openviking-learned's file for each new question, as openviking_learned_tau2_lme.py `render` makes each (the same
    find, ranking, budget, pick and leak scan), from the learned build's workspace served read-only; the mini's 120
    files copied byte for byte. Writes learned/served-full/ and served-full.json, leaks-full.json beside it."""
    from evals import builds, specs
    from evals.builds import openviking
    from evals.builds import openviking_learned_tau2_lme as OL
    bench = "lme"
    limit = OL.budget(bench)
    if limit != OL.BUDGET[bench]:
        raise SystemExit(f"the ampup-goal served advice's median is now {limit}, not the {OL.BUDGET[bench]} recorded")
    spec = builds.spec("longmemeval/openviking-learned")
    mini_dir = os.path.join(ROOT, OL.SERVED[bench])
    out = os.path.join(LEARNED_SERVED, "served-full")
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    for t in mini_ids():
        shutil.copyfile(os.path.join(mini_dir, f"{t}.md"), os.path.join(out, f"{t}.md"))
    mod = OL.advice_module(bench)
    number = getattr(mod, "NUMBER")
    acct, user = OL.ACCOUNTS[bench][1], OL.USERS[bench]
    index, scan = {}, {"numbers_left": {}, "redacted": {}, "left": {}}
    srv = openviking.Server(spec, a.ws, a.port)
    try:
        texts = {n[:-3]: OL.strip_meta(t) for n, t in OL.experiences(srv.url, acct, user).items()}
        root = f"viking://user/{user}/memories/experiences/"
        for task in new_ids():
            query = mod.question(task)
            got = OL.call(srv.url, "/api/v1/search/find", acct, user,
                          {"query": query, "target_uri": root.rstrip("/"), "limit": len(texts) + 10})
            ranked, seen = [], set()
            for h in (got.get("result") or {}).get("memories") or []:
                uri = h.get("uri", "")
                name = uri[len(root):].split("/", 1)[0].removesuffix(".md") if uri.startswith(root) else None
                if name in texts and name not in seen:
                    seen.add(name)
                    ranked.append((name, float(h.get("score") or 0.0)))
            ranked.sort(key=lambda x: (-x[1], x[0]))
            text, shown = OL.pick(bench, ranked, texts, limit)
            if not shown:
                text = mod.NO_ADVICE
            for hit in OL._leak_hits(bench, task, text):
                if number.match(hit):
                    scan["numbers_left"][task] = hit
                    continue
                text, n = OL.redact(bench, task, text, hit)
                if n:
                    scan["redacted"].setdefault(task, []).append({"string": hit, "occurrences": n})
                else:
                    scan["left"].setdefault(task, []).append(hit)
            with open(os.path.join(out, f"{task}.md"), "w") as f:
                f.write(text.rstrip() + "\n")
            index[task] = {"fold": 1, "account": acct, "query_sha256": hashlib.sha256(query.encode()).hexdigest(),
                           "ranked": len(ranked), "experiences": len(texts), "chars": len(text.rstrip()),
                           "shown": shown}
    finally:
        srv.close()
    rel = os.path.relpath(out, ROOT)
    with open(os.path.join(LEARNED_SERVED, "served-full.json"), "w") as f:
        json.dump({"budget_chars": limit, "budget_from": OL.AMPUP_SERVED[bench], "build": spec["ref"],
                   "archive_sha256": (spec.get("workspace_archive") or {}).get("sha256"),
                   "mini": {"copied_from": OL.SERVED[bench], "files": len(mini_ids())}, "tasks": index},
                  f, indent=1, sort_keys=True)
        f.write("\n")
    with open(os.path.join(LEARNED_SERVED, "leaks-full.json"), "w") as f:
        json.dump({**scan, "scan": OL.SCAN[bench] + " (the 279 new questions; the mini's 120 as in leaks.json)"},
                  f, indent=1, sort_keys=True)
        f.write("\n")
    print(json.dumps({"served": len(os.listdir(out)), "rendered": len(index), "budget": limit,
                      "sha256": specs.content_hash(rel), "leaks": scan}, indent=1))
    return 1 if scan["left"] else 0


def check(a):
    """What the full arms may serve: every scored question sealed and no dev (practice) question among them; each
    folder one file per sealed question; the mini's files byte-identical to what the mini served; every notes file a
    note or no advice; no non-number match of a question's answer left. Writes check.json."""
    from evals import specs
    test, mini, dev = test_ids(), mini_ids(), ids("data/longmemeval/dev.txt")
    out = {"sealed": len(test), "dev": len(dev), "dev_and_sealed": sorted(set(test) & set(dev)),
           "mini_outside_sealed": sorted(set(mini) - set(test))}
    practised = {json.loads(line)["task"] for g in GOALS
                 for line in open(os.path.join(LME, GOALS[g]["dir"], "runs", "fold1.jsonl")) if line.strip()}
    from evals.adapters import longmemeval as L
    qs = L.questions()
    out["practised_questions"] = len(practised)
    out["practised_and_scored"] = sorted(practised & set(test))
    out["practised_not_dev"] = sorted(practised - set(dev))
    out["practice_question_texts_also_scored"] = sorted({qs[t]["question"] for t in practised}
                                                        & {qs[t]["question"] for t in test})
    sp, base = C.split_module(), advice_module("goal")
    folders = {"goal": (os.path.join(HERE, "goal", "notes"), C.notes_dir("goal", "full")),
               "nogoal": (os.path.join(HERE, "nogoal", "notes"), C.notes_dir("nogoal", "full")),
               "k0": (os.path.join(HERE, "k0", "notes"), os.path.join(LME, "ampup-curve-1", "k0", "notes")),
               "openviking-learned": (os.path.join(LEARNED_SERVED, "served-full"), os.path.join(LEARNED_SERVED, "served"))}
    bad = []
    for name, (d, mini_src) in folders.items():
        files = sorted(os.listdir(d)) if os.path.isdir(d) else []
        row = {"files": len(files), "one_per_sealed": files == sorted(f"{t}.md" for t in test)}
        row["mini_identical"] = all(open(os.path.join(d, f"{t}.md"), "rb").read()
                                    == open(os.path.join(mini_src, f"{t}.md"), "rb").read() for t in mini)
        hits, nums = {}, {}
        for f in files:
            text = open(os.path.join(d, f)).read()
            if name != "openviking-learned":
                if "## Procedure:" in text or not (text == C.NO_ADVICE + "\n" or text.startswith("Situation: `")):
                    bad.append(f"{name}/{f}: not a note")
            for h in base.leaks(f[:-3], text):
                (nums if base.NUMBER.match(h) else hits)[f[:-3]] = h
        row.update(non_number_hits=hits, numbers_left=len(nums), sha256=specs.content_hash(os.path.relpath(d, ROOT)))
        if name == "k0":
            row["all_no_advice"] = all(open(os.path.join(d, f)).read() == C.NO_ADVICE + "\n" for f in files)
        out[name] = row
        if not (row["one_per_sealed"] and row["mini_identical"]) or hits:
            bad.append(f"{name}: {row}")
    if (out["dev_and_sealed"] or out["mini_outside_sealed"] or out["practised_and_scored"] or out["practised_not_dev"]
            or out["practice_question_texts_also_scored"]):
        bad.append("a scored question was practised")
    out["ok"] = not bad
    with open(os.path.join(HERE, "check.json"), "w") as f:
        json.dump(out, f, indent=1, sort_keys=True)
        f.write("\n")
    print(json.dumps({k: (v if not isinstance(v, dict) else {x: y for x, y in v.items() if x != "numbers_left"})
                      for k, v in out.items()}, indent=1))
    if bad:
        raise SystemExit("; ".join(bad[:5]))


# Each full arm, and the mini session and arm whose traces hold what the mini served each mini question.
MINI_TWIN = {"ampup-goal-notes": ("2026-10-22-mini-lme-skills-curve", "ampup-goal-notes-full"),
             "ampup-nogoal-notes": ("2026-10-22-mini-lme-skills-curve", "ampup-nogoal-notes-full"),
             "ampup-notes-k0": ("2026-10-22-mini-lme-skills-curve", "ampup-notes-k0"),
             "openviking": ("2026-10-20-mini-lme-2", "openviking"),
             "openviking-learned": ("2026-10-21-mini-lme-ovruns-advice", "openviking-learned")}


def contexts(a):
    """What a full arm shows each mini question (memory and advice, made by the adapter from the full builds), against
    what the mini's arm showed it (its trace's `context`), byte for byte. Writes contexts-<arm>.json."""
    import tempfile
    from evals import specs
    from evals.adapters import longmemeval as L
    bench = specs.benchmark("longmemeval")
    arm = specs.arm(bench, a.arm)
    session, twin = MINI_TWIN[a.arm]
    tmp = tempfile.mkdtemp(prefix="lme-full-ctx-")
    ad = L.LongMemEval(bench, tmp)
    pins = ad.preflight([arm], specs.model("haiku55-medium"), None)
    same, diff = [], {}
    try:
        for t in mini_ids():
            _, ctx, _ = ad.context(L.questions()[t], arm)
            note = ad.advice(t, arm)
            if note:
                ctx = f"{L.ADVICE_HEAD}{note}\n\n{ctx}"
            tr = json.load(open(os.path.join(ROOT, "results", "longmemeval", session, "traces", twin, "run0", f"{t}.json")))
            if tr["context"] == ctx:
                same.append(t)
            else:
                a_, b_ = tr["context"], ctx
                k = next((i for i in range(min(len(a_), len(b_))) if a_[i] != b_[i]), min(len(a_), len(b_)))
                diff[t] = {"mini_chars": len(a_), "full_chars": len(b_), "first_difference_at": k}
    finally:
        ad.ms.stop()
        if ad.ov_server:
            ad.ov_server.close()
    out = {"arm": a.arm, "mini": f"{session}/{twin}", "identical": len(same), "differ": diff,
           "build": {k: v for k, v in pins.items() if k in ("memstore", "openviking")}}
    with open(os.path.join(HERE, f"contexts-{a.arm}.json"), "w") as f:
        json.dump(out, f, indent=1, sort_keys=True, default=str)
        f.write("\n")
    print(json.dumps({"arm": a.arm, "identical": len(same), "differ": len(diff)}))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    for name in ("restore", "notes"):
        p = sub.add_parser(name)
        p.add_argument("goal", choices=sorted(GOALS))
    p = sub.add_parser("route")
    p.add_argument("goal", choices=sorted(GOALS))
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--shim", required=True, help="the claude -p shim's base URL (evals/claude_shim.py)")
    sub.add_parser("k0")
    p = sub.add_parser("learned")
    p.add_argument("--ws", required=True)
    p.add_argument("--port", type=int, default=9912)
    sub.add_parser("check")
    p = sub.add_parser("contexts")
    p.add_argument("arm", choices=sorted(MINI_TWIN))
    a = ap.parse_args()
    rc = {"restore": restore, "route": route, "notes": notes, "k0": k0, "learned": learned, "check": check,
          "contexts": contexts}[a.cmd](a)
    sys.exit(rc if isinstance(rc, int) else 0)


if __name__ == "__main__":
    main()
