"""Sessions and run manifests (EV5).

A session is a set of runs launched together; every comparison is made within one. Its rows,
traces and manifests live in results/<benchmark>/<session>/. Each `evals run` into a session writes
a manifest, manifest-<n>.json, before its first task starts. The manifest pins:
- the commits of this repo, the harness and the other repos it uses;
- the model and customer, the judge and the memory builds;
- the machine, and the retry rule.
A later run into the same session must pin the same things, or it is refused: a session whose
runs differ in setup would compare arms across setups. One thing may grow: an advice stream carried on between two
runs (evals/builds/advice_stream.py, `--resume --pairs N`) is the same build as long as every row an earlier run could
read is still there, unchanged (`stream_grew`): a frozen row never changes, so a session reviews the pairs as the
stream reaches them.

A session may carry on at a later commit of this repo, but only when a run says so: `evals run --carry-on WHY`. Its
manifest records `carries_on` (the commits it carries the session on from, the commit it carries it to, why, when),
and the session's later runs at that commit need no flag. Everything else must still be the same, every other repo's
commit too; the checkout must be clean, and its commit must descend from each earlier run's (`later_commit`). A
plain commit mismatch is still refused. The user allowed it for runs whose answers are checked identical across the
commits (a harness speedup checked old harness against new on the same state), so a
long session isn't started again for a change that can't move its numbers. The session's runs then fall into
segments, one per commit in the order they started (`segments`), each with the rows (task, arm, run) it produced; a
run's manifest records its segment, and the rows it wrote once it ends. `evals report`, `evals compare` and the
tables name a session's segments wherever they name the session (`provenance`).

A session's run may also take a row from another session in place of running it (`evals run --reuse-from S`,
evals/runner.py `reusable`): the same task, arm, run and model, judged there, run with the same setup but the memory
build (`same_setup`: every pinned field and the arm's harness pins; this repo's commit the same, or S carried on to
it) and asked the same (the adapter's `reuse_key`, under each run's manifest). The row keeps what it was (its answer, judgement and cost) and says where it came from
(`source.reused_from`); its run's manifest lists it (`reused`), and `provenance` names it beside the segments.

A session never mixes transports (`evals run --transport`), with one exception: OpenRouter and openrouter-flex are the
bot's same call to the same model, flex asking OpenRouter for OpenAI's cheaper tier of it first (SAME_CALL), so a run
may carry a session on through the other. Its manifest records the switch (`transport_switch`: from, to, when, and each
arm's rows before it, the index of the first row it wrote), and each row it writes says its transport
(`setup.transport`) and its manifest (`source.manifest`).
"""
import datetime
import glob
import hashlib
import json
import os
import platform
import socket
import subprocess

from evals import results as R

# Fields two runs of one session must share; the rest (times, counts, argv) may differ.
PINNED = ("benchmark", "model", "customer", "judge", "retry", "builds", "commits", "harness", "unit", "machine_kind",
          "transport")   # (`transport` only where it isn't OpenRouter: evals run --transport codex|openrouter-flex)
# Transports that are one call at different prices: a session may switch between them (`transport_switch`)
SAME_CALL = ("openrouter", "openrouter-flex")
# Harness pins keyed by arm (the code-review adapter's advice and prompt per arm, EnterpriseWorldShift's world models):
# two runs are compared on the arms both run, as builds are, so a later run may run some of a session's arms alone.
PER_ARM = ("advice", "prompts", "world_models")
# What an advice stream's build pin (evals/specs.py `_build`) gains as the stream is carried on: more pairs frozen, so
# another sha256 of its advice and of its store's archive, and pinned once it runs to its end.
STREAM_GROWS = ("pinned", "advice_sha256", "pairs", "stopped", "archive_sha256")
HARNESS_KEY = "harness"   # this harness's checkout, in a manifest's `commits` (the published runs' manifests name the
# private repository the harness came from under another key)


def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")


PIN_FILE = ".evals-git-pin.json"


def git_pin(path):
    """Commit, branch and local changes of a git checkout; None if it isn't one. A copy shipped to a VM without its
    .git (evals.remote) carries the checkout's pin in .evals-git-pin.json, written where it was copied from."""
    p = os.path.join(R.ROOT, path) if not os.path.isabs(path) else path
    if not os.path.exists(os.path.join(p, ".git")) and os.path.exists(os.path.join(p, PIN_FILE)):
        with open(os.path.join(p, PIN_FILE)) as f:
            return json.load(f)

    def git(*args):
        r = subprocess.run(["git", "-C", p, *args], capture_output=True, text=True)
        return r.stdout.strip() if r.returncode == 0 else None

    commit = git("rev-parse", "HEAD")
    if not commit:
        return None
    diff = git("diff", "HEAD") or ""
    return {"path": R.rel(p) if p.startswith(R.ROOT) else p, "commit": commit,
            "branch": git("branch", "--show-current"), "dirty": bool(diff),
            "diff_sha256": hashlib.sha256(diff.encode()).hexdigest() if diff else None}


def machine():
    return {"host": socket.gethostname(), "system": platform.system(), "release": platform.release(),
            "machine": platform.machine(), "cpus": os.cpu_count(), "python": platform.python_version()}


def session_dir(benchmark, session):
    return os.path.join(R.RESULTS, benchmark, session)


def manifests(benchmark, session, tag=None):
    """A session's manifests in order: manifest-<n>.json, or a shard's manifest-<tag>-<n>.json (evals.remote)."""
    out = []
    pat = f"manifest-{tag}-*.json" if tag else "manifest-*.json"
    def order(p):
        tag_, _, n = os.path.basename(p)[len("manifest-"):-len(".json")].rpartition("-")
        return tag_, int(n)

    for p in sorted(glob.glob(os.path.join(session_dir(benchmark, session), pat)), key=order):
        with open(p) as f:
            out.append((p, json.load(f)))
    return out


def prefix_sha256(path, n):
    """sha256 of the first `n` lines of a file (a repo path), as the file was when it held only those; None if it
    holds fewer."""
    p = os.path.join(R.ROOT, path) if not os.path.isabs(path) else path
    h, got = hashlib.sha256(), 0
    with open(p, "rb") as f:
        for line in f:
            if got == n:
                break
            h.update(line)
            got += 1
    return h.hexdigest() if got == n else None


def stream_grew(old, new):
    """Whether build pin `new` is `old`'s advice stream carried on: the same build id, or a build that carries `old`'s
    on at another memstore (`continues`, evals/builds/advice_stream.continue_from: its store and advice file are
    `old`'s copied under its own id); the same pins but what grows (STREAM_GROWS), no fewer pairs, and the advice
    `old` pinned still the first rows of the advice file, byte for byte (its sha256 over the first `pairs` rows)."""
    a, b = (x.get("detail") if isinstance(x, dict) else None for x in (old, new))
    if not (isinstance(a, dict) and isinstance(b, dict) and a.get("advice_sha256") and b.get("advice")):
        return False
    carried = old.get("id") in (b.get("continues") or [])
    if (old.get("id") != new.get("id") and not carried) or (b.get("pairs") or 0) < (a.get("pairs") or 0):
        return False
    grows = STREAM_GROWS + ("continues",) + (("store", "advice") if carried else ())
    if {k: v for k, v in a.items() if k not in grows} != {k: v for k, v in b.items() if k not in grows}:
        return False
    try:
        return prefix_sha256(b["advice"], a.get("pairs") or 0) == a["advice_sha256"]
    except OSError:
        return False


def transport(m):
    """A manifest's transport: `openrouter` where it names none (a run from before --transport, or through OpenRouter)."""
    return m.get("transport") or "openrouter"


def switches(old, new):
    """Whether a run may carry on a session run through `old`'s transport through `new`'s: the same call (SAME_CALL)."""
    return transport(old) in SAME_CALL and transport(new) in SAME_CALL


# Harness fields recorded in a manifest but not compared between a session's runs: how many calls ran at once
# changes no answer, so a session may be resumed with fewer workers (a usage window running low). PRBench's answerer.
RECORDED_ONLY = (("answerer", "workers"),)


def _harness(h, arms=None, same_call=False):
    """A run's harness pins less the count of each advice arm's frozen pairs, which its build pin covers (and lets
    grow only as `stream_grew` says), and less what is recorded only (RECORDED_ONLY); with `arms`, its per-arm pins
    (PER_ARM) for those arms alone; with `same_call`, less the transport's pin (`switches`)."""
    if not isinstance(h, dict):
        return h
    out = dict(h)
    for part, key in RECORDED_ONLY:
        if isinstance(out.get(part), dict) and key in out[part]:
            out[part] = {k: v for k, v in out[part].items() if k != key}
    if same_call:
        out.pop("transport", None)
    if isinstance(h.get("advice"), dict):
        out["advice"] = {n: {k: v for k, v in (x or {}).items() if k != "pairs"} for n, x in h["advice"].items()}
    for k in PER_ARM if arms is not None else ():
        if isinstance(out.get(k), dict):
            out[k] = {n: v for n, v in out[k].items() if n in arms}
    return out


def differences(old, new):
    """Pinned fields that differ. Builds, and the harness's per-arm pins (PER_ARM), are compared per arm, for the
    arms both runs have: a later run may add an arm (a hill climb adds one per goal version) or run some arms alone,
    but an arm's build may not change, except an advice stream carried on (`stream_grew`)."""
    # Match JSON-persisted YAML keys when resuming a session.
    new = json.loads(json.dumps(new))
    both = set(old["arms"]) & set(new["arms"]) if old.get("arms") is not None and new.get("arms") is not None else None
    out = []
    for k in PINNED:
        if k == "builds":
            a, b = old.get(k) or {}, new.get(k) or {}
            if any(a[n] != b[n] and not stream_grew(a[n], b[n]) for n in a.keys() & b.keys()):
                out.append(k)
        elif k == "harness":
            same = switches(old, new)
            if _harness(old.get(k), both, same) != _harness(new.get(k), both, same):
                out.append(k)
        elif k == "transport":
            if transport(old) != transport(new) and not switches(old, new):
                out.append(k)
        elif old.get(k) != new.get(k):
            out.append(k)
    return out


def _commit(m):
    return ((m.get("commits") or {}).get(HARNESS_KEY) or {}).get("commit")


def same_setup(old, new, arm):
    """Whether two runs, of any sessions, ran `arm` the same way but for its memory build and this repo's commit
    (which `--reuse-from` checks otherwise): every other pinned field, every other repo's commit, the arm's harness
    pins."""
    a, b = ({**m, "arms": [arm]} for m in (old, new))
    if set(differences(a, b)) - {"builds", "commits"}:
        return False
    return ({k: v for k, v in (old.get("commits") or {}).items() if k != HARNESS_KEY}
            == {k: v for k, v in (json.loads(json.dumps(new.get("commits") or {}))).items() if k != HARNESS_KEY})


def descends(old, new):
    """Whether commit `new` of this repo is `old` or descends from it."""
    r = subprocess.run(["git", "-C", R.ROOT, "merge-base", "--is-ancestor", old, new], capture_output=True)
    return r.returncode == 0


def later_commit(old, new):
    """Why manifest `new` can't carry `old`'s session on at its commit of this repo; None if it can: every other
    repo's commit the same, this repo's checkout clean, at a commit that descends from `old`'s."""
    a, b = old.get("commits") or {}, new.get("commits") or {}
    if {k: v for k, v in a.items() if k != HARNESS_KEY} != {k: v for k, v in b.items() if k != HARNESS_KEY}:
        return "another repo's commit differs too"
    was, now_ = a.get(HARNESS_KEY) or {}, b.get(HARNESS_KEY) or {}
    if not now_.get("commit") or now_.get("dirty"):
        return "this checkout has local changes: a session carries on only at a commit"
    if not was.get("commit") or not descends(was["commit"], now_["commit"]):
        return f"{now_['commit'][:9]} doesn't descend from {(was.get('commit') or 'no commit')[:9]}"
    return None


def _segments(ms):
    """Manifests [(path, manifest)] grouped by this repo's commit, in the order they started."""
    out = []
    for p, m in sorted(ms, key=lambda pm: pm[1].get("started_at") or ""):
        c = _commit(m)
        if not out or out[-1]["commit"] != c:
            out.append({"commit": c, "started_at": m.get("started_at"), "manifests": [],
                        **({"carries_on": m["carries_on"]} if m.get("carries_on") else {})})
        out[-1]["manifests"].append(os.path.basename(p))
    return out


def segments(benchmark, session):
    """The session's segments: its runs grouped by the commit of this repo they ran at, in the order they started,
    each [{commit, started_at, manifests, rows: [[task, arm, run], ...], carries_on?}]; the rows each produced, read
    from the session's rows (their `source.manifest`). One segment unless the session was carried on."""
    produced = {}
    for r in R.load(benchmark, session):
        name = (r.get("source") or {}).get("manifest")
        if name:
            produced.setdefault(name, []).append([r["task"], r["arm"], r["run"]])
    out = _segments(manifests(benchmark, session))
    for s in out:
        s["rows"] = sorted(x for n in s["manifests"] for x in produced.get(n, []))
    return out


def provenance(benchmark, session):
    """A session's segments and the rows its runs reused from other sessions, in a line; None when it ran at one
    commit and reused nothing (or has no manifests)."""
    ms = manifests(benchmark, session)
    reused = {}
    for _, m in ms:
        if (m.get("reused") or {}).get("rows"):
            reused[m["reused"]["from"]] = reused.get(m["reused"]["from"], 0) + len(m["reused"]["rows"])
    said = "; ".join(f"{n} rows reused from {s} (judged there, asked the same)" for s, n in sorted(reused.items()))
    if len(_segments(ms)) < 2:   # (its rows aren't read)
        return f"{session}: {said}" if said else None
    seg = segments(benchmark, session)
    return f"{session} ran at {len(seg)} commits: " + "; then ".join(
        f"{(s['commit'] or 'no commit')[:9]} from {s['started_at']} ({len(s['rows'])} rows"
        + (f", carried on: {s['carries_on']['why']}" if s.get("carries_on") else "") + ")" for s in seg) + (
        f"; {said}" if said else "")


def write(benchmark, session, manifest, tag=None, carry_on=None):
    """Write the next manifest of a session, after checking it pins what the earlier ones did. A shard of a run
    split across VMs (evals.remote) tags its manifests (`s2of6`), so the shards' manifests don't collide when
    their rows are brought together. `carry_on` (why) lets this run carry the session on at a later commit of this
    repo (`later_commit`), recorded as the manifest's `carries_on`; a run at a commit the session was carried on to
    needs none. The manifest records its segment (`segment`: this repo's commit, when the segment started)."""
    prev = manifests(benchmark, session, tag)
    commit = _commit(manifest)
    if prev:
        carried = {m["carries_on"]["to"] for _, m in prev if m.get("carries_on")}
        diff, came_from, why_not = set(), set(), set()
        # every earlier run's: what an advice stream gave each of them must still be what it gives now
        for _, m in prev:
            d = differences(m, manifest)
            if "commits" in d and (carry_on or commit in carried):
                no = later_commit(m, manifest)
                if no is None:
                    d.remove("commits")
                    came_from.add(_commit(m))
                else:
                    why_not.add(no)
            diff.update(d)
        if diff:
            raise SystemExit(f"session {session} was run with a different {', '.join(sorted(diff))}"
                             + (f" (not carried on: {'; '.join(sorted(why_not))})" if why_not else "")
                             + "; start a new session (--session) to change the setup"
                             + (", or carry it on at this later commit with --carry-on WHY, if its answers are "
                                "the same at both" if diff == {"commits"} and not carry_on else ""))
        if came_from and commit not in carried:
            manifest["carries_on"] = {"from": sorted(came_from), "to": commit, "why": carry_on, "at": now()}
        last = max((m for _, m in prev), key=lambda m: m.get("started_at") or "")
        manifest.pop("transport_switch", None)   # (this run's own, below)
        if transport(last) != transport(manifest):
            manifest["transport_switch"] = {
                "from": transport(last), "to": transport(manifest), "at": now(),
                "after": os.path.basename(max(prev, key=lambda pm: pm[1].get("started_at") or "")[0]),
                # each arm's rows before the switch: the index of the first row this run writes
                "rows_before": {a: _rows(benchmark, session, a) for a in manifest.get("arms") or []}}
    seg = _segments(prev)
    manifest["segment"] = {"commit": commit, "started_at": seg[-1]["started_at"] if seg and seg[-1]["commit"] == commit
                           else manifest.get("started_at") or now()}
    d = session_dir(benchmark, session)
    os.makedirs(d, exist_ok=True)
    p = os.path.join(d, f"manifest-{tag + '-' if tag else ''}{len(prev) + 1}.json")
    with open(p, "w") as f:
        json.dump(manifest, f, indent=1)
        f.write("\n")
    return p


def _rows(benchmark, session, arm):
    p = os.path.join(session_dir(benchmark, session), f"{arm}.jsonl")
    if not os.path.exists(p):
        return 0
    with open(p) as f:
        return sum(1 for line in f if line.strip())


def finish(path, **fields):
    with open(path) as f:
        m = json.load(f)
    m.update(fields, ended_at=now())
    with open(path, "w") as f:
        json.dump(m, f, indent=1)
        f.write("\n")
