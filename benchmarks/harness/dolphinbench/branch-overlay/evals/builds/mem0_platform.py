"""mem0 Platform builds (`system: mem0-platform`): a benchmark's sources and its graded practice runs in the hosted
Mem0 Platform, as the generic-memory arm (`openviking-runs`) has them in OpenViking. The mem0 arms read them through
the same gateway as OpenViking's, with mem0 behind it (evals/adapters/dolphinbench/ov_memory.py).

evals/builds/mem0_ingest.py makes the store (`docs`, `episodes`, `add`, `export`): every document goes into mem0 with
mem0's own extraction, one mem0 user id per collection (evals/mem0_platform.py). The memories live on the Platform, so
there is no archive to restore. What stays here is the ingest's folder (the spec's `mem0_platform.dir`, beside the
worktrees and not in the repo): docs.jsonl.gz, the documents a hit names and read_memory prints, and what `export` read
back, summary.json and memories.jsonl.gz.

Each collection is spread over several mem0 user ids (its shards: evals/mem0_platform.py), and each row of
docs.jsonl.gz names its document's. `python -m evals build <spec>` makes nothing and calls no model: it checks that
folder against the sha256s the spec pins and every user id's memories against what `export` counted (the spec pins
each collection's total), then records the manifest. The Platform keeps no snapshots, so a run checks the counts again
before it starts (`check`): a store that has grown or lost memories since is another build.
"""
import concurrent.futures as cf
import hashlib
import json
import os

from evals import results as R

DOCS, SUMMARY, MEMORIES, EPISODES = "docs.jsonl.gz", "summary.json", "memories.jsonl.gz", "episodes.jsonl"


def folder(s):
    """The ingest's folder: the spec's `mem0_platform.dir`, from the repo root unless absolute."""
    d = os.path.expanduser(s["mem0_platform"]["dir"])
    return d if os.path.isabs(d) else os.path.normpath(os.path.join(R.ROOT, d))


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def summary(s):
    """What `mem0_ingest.py export` wrote (summary.json), or None before it has run."""
    p = os.path.join(folder(s), SUMMARY)
    if not os.path.exists(p):
        return None
    with open(p) as f:
        return json.load(f)


def count(client, uid):
    """How many memories one mem0 user id holds: the listing's `count`, one call rather than every page."""
    r = client.call("POST", "/v2/memories/?page=1&page_size=1", {"filters": {"AND": [{"user_id": uid}]}})
    if isinstance(r, dict) and isinstance(r.get("count"), int):
        return r["count"]
    return len(client.memories(uid))


def check(s, client=None, docs=None):
    """The build's collections on the Platform, checked against what its ingest exported: {memories: {collection: n},
    by_user_id: {user id: n}, expected, docs_sha256, memories_sha256}. Refuses documents other than the pinned ones, a
    collection whose total isn't the spec's, a user id whose count isn't summary.json's, and an empty collection.
    Before `export` has run there is nothing to compare the counts with, so only emptiness is checked: a run then is
    unpinned, and says so. `docs` is the build's evals.mem0_platform.Docs, if the caller has it loaded."""
    from evals import mem0_platform as M
    p, ref = s["mem0_platform"], s.get("ref", s.get("name"))
    path = os.path.join(folder(s), DOCS)
    if not os.path.exists(path):
        raise SystemExit(f"{ref}: no {path} (evals/builds/mem0_ingest.py docs --out {folder(s)})")
    got_docs = sha256(path)
    if got_docs != p["docs_sha256"]:
        raise SystemExit(f"{ref}: {path} isn't the documents the spec pins (sha256 {got_docs})")
    docs = docs or M.Docs(path)
    uids = {c: docs.uids([c]) for c in sorted(p["docs"])}
    sm = summary(s) or {}
    exported = sm.get("memories") or {}   # per user id
    if p.get("memories_sha256") and sm.get("memories_sha256") and p["memories_sha256"] != sm["memories_sha256"]:
        raise SystemExit(f"{ref}: the spec's memories_sha256 isn't summary.json's")
    pinned = {c: n for c, n in (p.get("memories") or {}).items() if n is not None}
    totals = {c: sum(exported.get(u, 0) for u in us) for c, us in uids.items()} if exported else {}
    if pinned and totals and pinned != totals:
        raise SystemExit(f"{ref}: the spec's memory counts aren't summary.json's ({pinned} vs {totals})")
    client = client or M.Mem0()
    flat = [u for us in uids.values() for u in us]
    with cf.ThreadPoolExecutor(8) as ex:   # one call a user id; about 90 of them for DolphinBench
        by_uid = dict(zip(flat, ex.map(lambda u: count(client, u), flat)))
    got = {c: sum(by_uid[u] for u in us) for c, us in uids.items()}
    want = pinned or totals
    bad = {c: (n, want.get(c)) for c, n in got.items() if want and n != want.get(c)}
    bad.update({u: (n, exported.get(u, 0)) for u, n in by_uid.items() if exported and n != exported.get(u, 0)})
    empty = sorted(c for c, n in got.items() if not n)
    if bad or empty:
        raise SystemExit(f"{ref}: the Mem0 Platform's collections don't hold what the build exported "
                         f"(memories, expected): {bad or {c: got[c] for c in empty}}")
    return {"memories": got, "by_user_id": by_uid, "expected": want or None, "docs_sha256": got_docs,
            "memories_sha256": p.get("memories_sha256") or sm.get("memories_sha256"), "user_ids": uids}


def make(s, bid, client=None):
    """Record the build mem0_ingest.py made: what the manifest holds. The spec must pin what `export` wrote, so the
    build's id names those memories."""
    p, ref = s["mem0_platform"], s["ref"]
    if not p.get("memories_sha256") or not p.get("memories") or None in p["memories"].values():
        raise SystemExit(f"{ref}: copy each collection's memories (summary.json's `memories` summed over its "
                         f"`user_ids`) and `memories_sha256` from {os.path.join(folder(s), SUMMARY)} into {s['path']} "
                         "first (mem0_ingest.py export writes it)")
    sm = summary(s)
    mems = os.path.join(folder(s), MEMORIES)
    if not sm or not os.path.exists(mems) or sha256(mems) != p["memories_sha256"]:
        raise SystemExit(f"{ref}: {mems} isn't the export the spec pins: run mem0_ingest.py export again, and copy "
                         "its counts and sha256 into the spec")
    got = check(s, client)
    eps = os.path.join(folder(s), EPISODES)
    return {
        "platform": {"api": p["api"], "dir": folder(s), "user_ids": got["user_ids"]},
        "mem0_platform": {"memories": got["memories"], "by_user_id": got["by_user_id"],
                          "docs_sha256": got["docs_sha256"], "memories_sha256": p["memories_sha256"],
                          "episodes_sha256": sha256(eps) if os.path.exists(eps) else None,
                          "exported_at": sm.get("exported_at")},
        "made": {"documents": sum(p["docs"].values()), "memories": sum(got["memories"].values()),
                 "documents_without_memories": sm.get("docs_without_memories")},
    }


def restore(s, m, client=None):
    """Nothing to unpack: the Platform holds the store. Checks it still holds what the build recorded, in words."""
    got = check(s, client)
    if got["by_user_id"] != m["mem0_platform"]["by_user_id"]:
        raise SystemExit(f"{s['ref']}: the Platform holds {got['memories']}, not the {m['mem0_platform']['memories']} "
                         f"build {m['id']} recorded")
    return (f"its {len(got['memories'])} collections ({len(got['by_user_id'])} mem0 user ids) on the Mem0 Platform "
            f"hold the {sum(got['memories'].values())} memories it recorded")
