"""Memory builds (EV2): an arm's memory, made from a benchmark's sources by a spec, before any run reads it.

A spec, evals/builds/<benchmark>/<name>.yaml, says which sources a memory is made from, how, and with which
system and settings. Its id is a hash of the spec, the content of every input it names and the system
version, so the same spec over the same inputs is the same build wherever it is made. Runs read a build;
they never build memory as a side effect.

- **memstore** (`system: memstore`): a workspace (`<workspace>_<id>`), its sources loaded, indexed and
  snapshotted through memstore's CLI. Arm specs read one of its scopes, pinned to the snapshot.
- **OpenViking** (`system: openviking`): the workspace the recorded run searched, restored from its archive.
  OpenViking writes an LLM summary of every file and searches by their embeddings, so indexing again would be
  another build.
- **Mem0 Platform** (`system: mem0-platform`): a store in the hosted Mem0 Platform, made by
  evals/builds/mem0_ingest.py. It can't be archived, so it is pinned by its memory counts and the sha256 of their
  export, and its documents (what a read prints) are fetched from their durable copy (evals/builds/mem0_hosted.py).

`python -m evals build <benchmark>/<name>` makes a build and writes its manifest to
evals/builds/<benchmark>/built/<name>-<id>.json: the workspace and snapshot, row counts, the index check and
the time it took, and what making it cost (`cost`: the model calls, their tokens and dollars; none for a build
that calls no model).

**A build is made once and reused by content.** Once its manifest is here, `evals build` restores it from its
pinned archive (sha-checked) and never makes it again; `--rebuild` makes it again, and refuses a build whose making
called a model unless `--spend` says to pay for it again. Runs never build: they read what is pinned. `python -m evals replay <benchmark>/<name>` asks the queries the recorded runs made
against the build and compares what comes back with what those runs got, and with what the previous build of
the same id gave (its answers' digest, carried in `previous`); the result goes in the manifest.

**Moving evals/memstore.lock never re-pays for a build.** A memstore build's id hashes the lock's commit, because the
engine shapes what the memory holds and answers, so a new lock is a new id with no manifest. A build is also known by
its `lineage`, everything its id hashes but the engine. Before making a build that calls a model (`calls_models`),
`make` looks for a recorded build of the same lineage under any id; if one called models, it refuses unless
`--rebuild --spend`, and says what that build cost and where it is kept.
"""
import glob
import hashlib
import json
import os
import re
import time

import yaml

from evals import results as R

DIR = os.path.join(R.ROOT, "evals", "builds")
# Spec fields that describe a build or how to check it, and so leave its id alone. `read_by` lists the other
# benchmarks whose arms read the build; `recorded_only` says why no run reads it (evals.keys.check_build);
# `serve_any_scope` reads every scope through one any-scope server before archiving (evals/builds/memstore.py);
# `max_usd` is where an advice stream stops to be carried on (evals/builds/advice_stream.py), not what it makes;
# `concurrency` is how many of its model calls are in flight at once (advice_stream.CONCURRENCY): how fast, never what
# is asked, so the same requests and the same memory; `timeouts` how long one may take (advice_stream.TIMEOUTS), the
# same request given up on sooner.
NOT_IN_ID = ("description", "recorded", "replay", "made_with", "read_by", "cost", "estimate", "recorded_only",
             "serve_any_scope", "max_usd", "concurrency", "timeouts")


def spec(ref):
    """The build spec `<benchmark>/<name>`."""
    bench, _, name = ref.partition("/")
    path = os.path.join(DIR, bench, f"{name}.yaml")
    if not name or not os.path.exists(path):
        raise SystemExit(f"no build spec at {R.rel(path)}")
    with open(path) as f:
        s = yaml.safe_load(os.path.expandvars(f.read()))
    return {**s, "ref": ref, "path": R.rel(path)}


def inputs(s):
    """Every repo file or folder the build reads, with its content hash."""
    from evals.specs import content_hash
    paths = [src["manifest"] for src in (s.get("sources") or {}).values() if src.get("manifest")]
    for load in s.get("loads") or []:
        paths += [load[k] for k in ("facts", "facts_md", "script", "documents", "targets") if load.get(k)]
        paths += list((load.get("ids") or {}).values())   # the id files of the splits a load reads (lme-corpus)
    if (s.get("mem0") or {}).get("patch"):   # the harness's ingest and retriever, as the patch records them
        paths.append(s["mem0"]["patch"])
    if (s.get("stream") or {}).get("goal"):   # the goal an advice stream compiles (evals/builds/advice_stream.py)
        paths.append(s["stream"]["goal"])
    return {p: content_hash(p) for p in sorted(set(paths))}


def system(s):
    """The system version a build is made with: memstore's pinned commit, or OpenViking's version."""
    if s["system"] == "memstore":   # the commit of evals/memstore.lock, or of the spec's own lock (`memstore.lock`)
        from evals.builds import memstore
        return {"memstore": memstore.lock(s)["commit"], "env": (s.get("memstore") or {}).get("env") or {}}
    if s["system"] == "openviking":
        return {"openviking": s["openviking"]["version"], "archive": s["workspace_archive"]["sha256"]}
    if s["system"] == "mem0":
        return {"mem0ai": s["mem0"]["version"]}
    if s["system"] == "mem0-platform":   # hosted: the API it lives at; what it holds is pinned by the spec's counts
        return {"mem0-platform": s["mem0_platform"]["api"]}
    raise SystemExit(f"{s['ref']}: unknown system {s['system']!r}")


def _hash(s, system_):
    body = {k: v for k, v in s.items() if k not in NOT_IN_ID + ("ref", "path")}
    blob = json.dumps({"spec": body, "inputs": inputs(s), "system": system_}, sort_keys=True)
    return hashlib.sha256(blob.encode()).hexdigest()[:16]


def build_id(s):
    return _hash(s, system(s))


def engine_free(sys_):
    """A build's system less memstore's engine (the lock's commit): what stays when the lock moves."""
    return {k: v for k, v in (sys_ or {}).items() if k != "memstore"}


def lineage(s):
    """What a build's id hashes but memstore's engine: the spec, its inputs and its settings. Builds of one lineage
    are the same spec over the same sources, made with different memstore commits."""
    return _hash(s, engine_free(system(s)))


def check_build(s):
    """evals.keys.check_build with the environment memstore would get here: a build and its replay call OpenRouter only,
    unless its spec is `recorded_only`; returns what it would call otherwise."""
    from evals import keys
    env = None
    if s["system"] == "memstore":
        from evals.builds import memstore
        env = memstore.env(s)
    return keys.check_build(s, env)


def calls_models(s):
    """Whether making this spec's build calls a model: its memstore env turns on extraction, compiling, advice or
    judging (evals.builds.memstore.env turns each off otherwise) or embeds through an API (MEMSTORE_EMBED other than
    local), or the spec records a cost. An OpenViking build is only ever restored from its archive, so making it calls
    none; nor does a Mem0 Platform build's, which only checks the hosted store its ingest made."""
    if s["system"] in ("openviking", "mem0-platform"):
        return False
    if s["system"] == "mem0":   # mem0's LLM extracts every document's memories
        return True
    from evals.builds.memstore import MODELS_OFF
    e = (s.get("memstore") or {}).get("env") or {}
    return (any(str(e.get(k, "off")).lower() != "off" for k in MODELS_OFF)
            or str(e.get("MEMSTORE_EMBED", "local")).lower() != "local" or spent(s) is not None)


def manifest_path(s, bid):
    bench, name = s["ref"].split("/")
    return os.path.join(DIR, bench, "built", f"{name}-{bid}.json")


def built(s):
    """The manifest of this spec's current build, if it has been made; else None."""
    p = manifest_path(s, build_id(s))
    if not os.path.exists(p):
        return None
    with open(p) as f:
        return json.load(f)


def save(s, manifest):
    p = manifest_path(s, manifest["id"])
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "w") as f:
        json.dump(manifest, f, indent=1, sort_keys=False)
        f.write("\n")
    return p


def spent(m):
    """What making a build cost in model calls, from its manifest (or spec): None if it called no model. A cost
    whose dollars weren't recorded still counts when it says `calls_models: true`."""
    c = (m or {}).get("cost") or {}
    return c if c.get("calls_models") or c.get("model_calls") or (c.get("usd") or 0) > 0 else None


def cost_line(c):
    """A cost in words: its dollars (or that they weren't recorded) and the models called."""
    models = sorted({x.get("model") for x in c.get("model_calls") or [] if isinstance(x, dict) and x.get("model")}
                    | set(c.get("models") or []))
    usd = c.get("usd")
    said = f"${usd:.2f}" if isinstance(usd, (int, float)) and usd > 0 else "its dollars weren't recorded"
    basis = c.get("usd_basis") or c.get("basis")
    return said + (f" ({basis})" if basis else "") + (f"; {', '.join(models)}" if models else "")


def recorded(s):
    """Every recorded build of this spec's lineage, whatever memstore it was made with, oldest first. A manifest made
    before `lineage` was recorded matches by its inputs, its system less the engine and its kind of store."""
    bench, name = s["ref"].split("/")
    want, ins, sys_ = lineage(s), inputs(s), engine_free(system(s))
    out = []
    for p in sorted(glob.glob(os.path.join(DIR, bench, "built", f"{name}-*.json"))):
        if not re.fullmatch(rf"{re.escape(name)}-[0-9a-f]{{16}}\.json", os.path.basename(p)):
            continue
        with open(p) as f:
            m = json.load(f)
        if m.get("lineage") == want or ("lineage" not in m and m.get("inputs") == ins
                                         and engine_free(m.get("system")) == sys_
                                         and ((m.get("store") or {}).get("kind") == "local") == (s.get("store") == "local")):
            out.append({**m, "_path": R.rel(p)})
    return sorted(out, key=lambda m: m.get("made_at") or "")


def where(m):
    """Where a made build is kept, in words: its archive, else its workspace and the catalog it was made in."""
    st = m.get("store") or {}
    if st.get("archive"):
        return f"store archive {st['archive']} (sha256 {st['sha256'][:12]}), durable copy {st.get('url')}"
    if m.get("archive"):
        return f"workspace archive {m['archive'].get('url')} (sha256 {m['archive'].get('sha256', '')[:12]})"
    cat = m.get("catalog") or {}
    return f"workspace {m.get('workspace')} at snapshot {m.get('snapshot')}, in catalog " + (
        cat.get("MEMSTORE_REST_URI") or cat.get("MEMSTORE_PLATFORM") or json.dumps(cat) or "unrecorded")


def missing(s):
    """Why a run finds this spec's build unmade, and what to do, in words. A run never makes a build."""
    bid, ref = build_id(s), s["ref"]
    old = [m for m in recorded(s) if m.get("id") != bid]
    if not old:
        return f"{ref} build {bid} not made (python -m evals build {ref})"
    o = old[-1]
    was = ((o.get("system") or {}).get("memstore") or "another memstore")[:12]
    if spent(o) and calls_models(s):
        return (f"{ref} build {bid} not made at evals/memstore.lock's memstore; build {o['id']} is the same spec at "
                f"memstore {was}, and making it called models: put the lock back at {was} to read it, or "
                f"`python -m evals build {ref} --rebuild --spend` pays for a new one")
    return (f"{ref} build {bid} not made at evals/memstore.lock's memstore (build {o['id']} is the same spec at "
            f"memstore {was}); `python -m evals build {ref}` makes it here, and calls no model")


def paid_before(s, bid):
    """The latest recorded build of this spec's lineage, made with another memstore (another id), whose making called a
    model; None if there is none."""
    paid = [m for m in recorded(s) if m.get("id") != bid and spent(m)]
    return paid[-1] if paid else None


def restore(s, m, work):
    """A made build back on this machine from its pinned archive, sha-checked; what was done, in words."""
    if s["system"] == "openviking":
        from evals.builds import openviking
        openviking.make(s, m["id"], work)   # a restore: download, check the sha256, unpack
        return f"its workspace is restored from its archive (sha256 {s['workspace_archive']['sha256'][:12]} checked)"
    if s["system"] == "mem0-platform" and "dir" in s["mem0_platform"]:
        # DolphinBench branch: the ingest's folder holds the documents; the Platform's counts are checked, nothing unpacked
        from evals.builds import mem0_platform
        return mem0_platform.restore(s, m)
    if s["system"] == "mem0-platform":
        from evals.builds import mem0_hosted
        return mem0_hosted.restore(s, m, work)
    from evals.builds import memstore
    if memstore.local(s) or s["system"] == "mem0":
        return memstore.restore_local(m)
    return f"its workspace {m.get('workspace')} is in the catalog it was made in"


def stream_spec(s, start=None):
    """An advice stream's spec with a pilot's start date in place of its own (`--start`): the history merged before it
    is skipped, which makes it another memory, so another build id."""
    if start is None:
        return s
    if not s.get("stream"):
        raise SystemExit(f"{s['ref']}: --start, --until and --pairs are an advice stream's (`stream:` in its spec)")
    return {**s, "stream": {**s["stream"], "start": str(start)}}


def _continued(s, bid):
    from evals.builds import advice_stream
    return advice_stream.continued(s, bid)


def incomplete(m):
    """Whether a made build is an advice stream that stopped early (a pilot, or over its budget)."""
    return (m or {}).get("stream", {}).get("complete") is False


def make(ref, work, replace=False, check_index=True, spend=False, resume=False, stream=None, continue_from=None,
         harness_was=None):
    """Make a build and write its manifest, or restore one made already (reused by content). `work` holds the
    prepared sources (not kept in the repo). `resume` finishes a local store's build that stopped partway (an extraction
    over its budget, or interrupted) from its progress file, paying only for what it hadn't done. `stream` holds an
    advice stream's pilot options ({start, until, pairs}; evals/builds/advice_stream.py): a stream that stopped early
    is carried on by `resume`. `continue_from` carries on another build of the same advice stream, made with another
    memstore, as this one (advice_stream.continue_from). `harness_was` is the harness commit an advice stream's cutoffs
    so far ran with (or, carried on, the other build's), for a progress file from before segments were recorded."""
    from evals.session import now
    stream = {k: v for k, v in (stream or {}).items() if v is not None}
    s = stream_spec(spec(ref), stream.get("start"))
    if (stream or continue_from) and not s.get("stream"):
        raise SystemExit(f"{ref}: --start, --until, --pairs and --continue-from are an advice stream's (`stream:` in "
                         "its spec)")
    bid = build_id(s)
    if continue_from and not replace:   # what the other build did, copied under this id: a stream carried on
        from evals.builds import advice_stream
        advice_stream.continue_from(s, bid, continue_from, harness_was)
    calls = check_build(s)   # OpenRouter only, unless it only records a past build
    os.makedirs(work, exist_ok=True)
    prev = built(s)
    if prev and not replace and incomplete(prev) and not resume:
        st = prev["stream"]
        print(f"{ref}: build {bid} is a stream that stopped after {st['pairs']['frozen']} of {st['pairs']['planned']} "
              f"pairs ({st['stopped']}); `--resume` carries it on, paying only for the rest")
        return prev
    if prev and not replace and not incomplete(prev):
        if resume and s.get("stream"):
            print(f"{ref}: build {bid} is a stream that ran to its end; nothing to resume")
        print(f"{ref}: build {bid} is made ({R.rel(manifest_path(s, bid))}); {restore(s, prev, work)}")
        return prev
    if calls and s["system"] != "openviking":   # an OpenViking build is restored from its archive: no model call
        raise SystemExit(f"{ref} is recorded-only ({s['recorded_only']}); making it again would call {'; '.join(calls)}")
    cost = spent(prev) or spent(s)
    # An OpenViking build is only ever restored from its archive: making it again calls no model.
    if prev and replace and cost and not spend and s["system"] != "openviking":
        raise SystemExit(f"{ref}: making build {bid} called models ({cost_line(cost)}); --rebuild pays for that "
                         "again: add --spend to rebuild it, or drop --rebuild to restore it")
    # A new id for a build already paid for: the lock (memstore's engine) moved. Paying again is asked for, never implied.
    # A stream carried on from another build (advice_stream.continue_from) pays only for the rest.
    carried = s.get("stream") and not replace and _continued(s, bid)
    old = None if prev or carried or not calls_models(s) or (replace and spend) else paid_before(s, bid)
    if old:
        was = (old.get("system") or {}).get("memstore") or "another memstore"
        raise SystemExit(
            f"{ref}: build {old['id']} ({old['_path']}) is this spec's build made with memstore {was[:12]}, and making it "
            f"called models ({cost_line(spent(old))}). Build {bid} is the same spec at evals/memstore.lock's "
            f"{system(s).get('memstore', '')[:12]}, so making it would pay for that again.\n"
            f"  It is kept at: {where(old)}.\n"
            f"  To read it: put evals/memstore.lock back at {was[:12]} and `python -m evals build {ref}` restores it "
            f"(arms pin it again).\n"
            f"  To pay for a new build at this memstore: python -m evals build {ref} --rebuild --spend")
    t0 = time.time()
    if s.get("stream"):   # an advice stream: loads, compiles and freezes advice a cutoff at a time
        from evals.builds import advice_stream
        made = advice_stream.make(s, bid, work, replace=replace,
                                  resume=(resume or incomplete(prev) or bool(carried)) and not replace,
                                  until=stream.get("until"), max_pairs=stream.get("pairs"), harness_was=harness_was)
    elif s["system"] == "memstore":
        from evals.builds import memstore
        made = memstore.make(s, bid, work, replace=replace, check_index=check_index, resume=resume)
    elif s["system"] == "mem0":
        from evals.builds import mem0
        made = mem0.make(s, bid, work, replace=replace)
    elif s["system"] == "mem0-platform" and "dir" in s["mem0_platform"]:
        # DolphinBench branch: made by evals/builds/mem0_ingest.py; recorded here from the ingest's folder, calling no model
        from evals.builds import mem0_platform
        made = mem0_platform.make(s, bid)
    elif s["system"] == "mem0-platform":   # checks the hosted store and fetches its documents; adds nothing
        from evals.builds import mem0_hosted
        made = mem0_hosted.make(s, bid, work)
    else:
        from evals.builds import openviking
        made = openviking.make(s, bid, work)
    manifest = {"build": ref, "id": bid, "lineage": lineage(s), "spec": s["path"], "inputs": inputs(s),
                "system": system(s), **made, "made_at": now(), "seconds": round(time.time() - t0, 1)}
    manifest.setdefault("cost", s.get("cost") or ({"calls_models": True, "usd": None} if calls_models(s)
                                                  else {"model_calls": None, "usd": 0}))
    # Made before (here, or the manifest in the repo): its answers are what this one must give. An advice stream's
    # aren't: its routing is a model's choice, so a stream made again is compared with nothing.
    prev = {} if s.get("stream") else (built(s) or {})
    answers = {r["arm"]: r["answers_sha256"] for r in prev.get("replay") or [] if r.get("answers_sha256")}
    if answers:
        manifest["previous"] = {"made_at": prev["made_at"], "snapshot": prev.get("snapshot"), "answers_sha256": answers}
    print(f"{ref}: build {bid} -> {R.rel(save(s, manifest))}")
    return manifest


def verify(ref, work, port=18990):
    """Replay the recorded runs' queries against this spec's build and record what matched."""
    from evals.builds import replay
    s = spec(ref)
    check_build(s)
    m = built(s)
    if not m:
        raise SystemExit(f"{ref}: build {build_id(s)} hasn't been made here; run `python -m evals build {ref}` first")
    m["replay"] = replay.run(s, m, work, port)
    before = (m.get("previous") or {}).get("answers_sha256") or {}
    for r in m["replay"]:
        r["same_as_previous"] = before[r["arm"]] == r["answers_sha256"] if r["arm"] in before else None
    p = save(s, m)
    for r in m["replay"]:
        print(f"{ref} {r['arm']}: {r['identical']} of {r['queries']} recorded queries give the recorded results"
              + (f"; {r['differ_total']} differ" if r["differ_total"] else "")
              + {True: "; every answer the same as the previous build's", False: "; answers differ from the "
                 "previous build's", None: ""}[r["same_as_previous"]])
    print(f"-> {R.rel(p)}")
    return m


def listing():
    out = []
    for p in sorted(glob.glob(os.path.join(DIR, "*", "*.yaml"))):
        ref = f"{os.path.basename(os.path.dirname(p))}/{os.path.basename(p)[:-5]}"
        s = spec(ref)
        m = built(s)
        out.append((ref, build_id(s), m))
    return out
