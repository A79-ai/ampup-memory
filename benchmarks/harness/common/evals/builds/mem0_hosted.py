"""Mem0 Platform builds (`system: mem0-platform`): a store in the hosted Mem0 Platform (api.mem0.ai), made by
evals/builds/mem0_ingest.py and recorded here. `python -m evals build` never adds to it; it checks it and pins it.

The Platform keeps no snapshot and can't be archived, so a build is pinned by what it holds: the spec says how many
memories each collection's user ids hold once the ingest exported them (summary.json), and the sha256 of that export
(memories.jsonl.gz). Making the build checks the store still holds those counts, summed over each collection's user
ids (one cheap call per user id: the first page of its memories, one row long, which carries the total), and fetches
the build's documents (docs.jsonl.gz: each document's text and the user id holding its memories, what a gateway's read
prints and which user ids its search ORs) from their durable copy, sha-checked. Each VM of a run gets that file
(evals/remote.py `stores`) and serves it beside its gateway, and its preflight checks the counts again
(evals/adapters/orca.py), so a run never searches a store that has changed since it was pinned.

Making it calls no model here: mem0's extraction ran on the Platform as the ingest added each document, and Opus 5.5
wrote the runs' episodes through evals/claude_shim.py before that; the spec's `cost` says what those were. So
evals.builds.calls_models is False for it, as for an OpenViking build restored from its archive.
"""
import gzip
import json
import os
import subprocess
from concurrent.futures import ThreadPoolExecutor

VM_STORES = "/opt/evals/stores"   # where a VM puts each shipped store (evals/remote.py), as for OpenViking's
PLACEHOLDER = "FILL"              # a spec value still to be read from the export's summary.json


def _sha(path):
    import hashlib
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def pending(s):
    """The spec's fields still waiting for the export (null, or PLACEHOLDER): a build can't be made until they're filled."""
    mp, docs = s.get("mem0_platform") or {}, s.get("docs") or {}
    fields = [(f"mem0_platform.collections.{c}.memories", v.get("memories"))
              for c, v in (mp.get("collections") or {}).items()]
    fields += [("mem0_platform.memories_sha256", mp.get("memories_sha256")),
               ("docs.url", docs.get("url")), ("docs.sha256", docs.get("sha256"))]
    return [k for k, v in fields if v is None or PLACEHOLDER in str(v)]


def docs_path(s, work):
    """Where the build's documents are kept on this machine (they travel to the VMs from here)."""
    return os.path.join(work, os.path.basename(s["docs"]["url"]))


def vm_docs(m):
    """Where a VM puts the build's documents."""
    return f"{VM_STORES}/mem0-{m['id']}/docs.jsonl.gz"


def fetch(s, work):
    """The build's documents here, from their durable copy if they aren't, sha-checked; their path."""
    d = s["docs"]
    p = docs_path(s, work)
    if not (os.path.exists(p) and _sha(p) == d["sha256"]):
        os.makedirs(work, exist_ok=True)
        r = subprocess.run(["gcloud", "storage", "cp", d["url"], p], capture_output=True, text=True)
        if r.returncode:
            raise SystemExit(f"{s['ref']}: no {p} here, and {d['url']} couldn't be fetched "
                             f"({(r.stderr or '').strip()[-300:]})")
    if _sha(p) != d["sha256"]:
        raise SystemExit(f"{d['url']} isn't the docs.jsonl.gz the spec pins (sha256 {d['sha256'][:12]})")
    return p


def user_ids(path):
    """{collection: [user id]}: the user ids holding each collection's memories, as docs.jsonl.gz names them."""
    out = {}
    with gzip.open(path, "rt") as f:
        for line in f:
            if line.strip():
                r = json.loads(line)
                out.setdefault(r["collection"], set()).add(r["uid"])
    return {c: sorted(u) for c, u in sorted(out.items())}


def documents(path):
    """{collection: documents} in docs.jsonl.gz."""
    out = {}
    with gzip.open(path, "rt") as f:
        for line in f:
            if line.strip():
                c = json.loads(line)["collection"]
                out[c] = out.get(c, 0) + 1
    return out


def count(mem, uid):
    """How many memories one user id holds: the first page of its memories, one row long, carries the total."""
    r = mem.call("POST", "/v2/memories/?page=1&page_size=1", {"filters": {"AND": [{"user_id": uid}]}})
    if not isinstance(r, dict) or not isinstance(r.get("count"), int):
        raise SystemExit(f"mem0 gave no memory count for {uid}")
    return r["count"]


def counts(mem, uids, workers=8):
    """{collection: memories}, summed over each collection's user ids ({collection: [user id]})."""
    flat = [(c, u) for c, us in uids.items() for u in us]
    with ThreadPoolExecutor(max_workers=workers) as ex:
        got = list(ex.map(lambda cu: count(mem, cu[1]), flat))
    out = {c: 0 for c in uids}
    for (c, _), n in zip(flat, got):
        out[c] += n
    return out


def check(want, uids, mem):
    """The store's memory counts per collection, refused (SystemExit) unless they are what was pinned (`want`)."""
    got = counts(mem, uids)
    bad = {c: (want.get(c), got.get(c)) for c in set(want) | set(got) if want.get(c) != got.get(c)}
    if bad:
        raise SystemExit("the Mem0 Platform store isn't the one pinned: " + "; ".join(
            f"{c} holds {g} memories, pinned {w}" for c, (w, g) in sorted(bad.items()))
            + " (an ingest added to it, or memories were deleted: export it again and pin the new build)")
    return got


def make(s, bid, work, mem=None):
    """Check the hosted store and fetch its documents: what the manifest records. `mem` is the Platform's client
    (evals/mem0_platform.py Mem0, with the key in ~/.config/mem0/key)."""
    left = pending(s)
    if left:
        raise SystemExit(f"{s['ref']}: the spec still waits for the export (evals/builds/mem0_ingest.py export, then "
                         f"its summary.json): fill {', '.join(left)}")
    mp = s["mem0_platform"]
    p = fetch(s, work)
    docs = documents(p)
    want_docs = {c: v["docs"] for c, v in mp["collections"].items()}
    if docs != want_docs:
        raise SystemExit(f"{p} holds {docs} documents per collection; the spec says {want_docs}")
    uids = user_ids(p)
    if mem is None:
        from evals import mem0_platform
        mem = mem0_platform.Mem0()
    want = {c: v["memories"] for c, v in mp["collections"].items()}
    got = check(want, uids, mem)
    return {"docs": {"url": s["docs"]["url"], "sha256": s["docs"]["sha256"], "bytes": os.path.getsize(p)},
            "mem0_platform": {"api": mp["api"], "user_ids": uids, "memories": got,
                              "memories_sha256": mp["memories_sha256"]}}


def restore(s, m, work):
    """A made build's documents back here, sha-checked; what was done, in words. The store itself is hosted."""
    p = fetch(s, work)
    return f"its documents are at {p} (sha256 {m['docs']['sha256'][:12]} checked); its store is the Mem0 Platform's"
