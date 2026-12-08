#!/usr/bin/env python3
"""The mem0 baseline's store: a benchmark's sources and its graded practice runs in the Mem0 Platform, as the
generic-memory arm (`openviking-runs`, evals/builds/openviking_runs_ingest.py) has them in OpenViking.

Inputs are exactly OpenViking's: the sources are the files of the `openviking` build's pinned workspace archive (each
file one document, named by its path under viking://resources, so a hit names what OpenViking's would), and the runs
are the same records (`id`, `task`, `trace`, `outcome`, `reward`, `reason`), each one document named
`<collection>/<id>` whose text is OpenViking's `run_text`. The models are memstore's: OpenViking's index of the runs
was summarised by Claude Opus 5.5, memstore's advice learner, so here Opus 5.5 writes each run up as an episode, and
that episode is what mem0 is given. mem0 extracts memories from every document with its own model (`infer=True`);
each memory carries its document (`metadata.doc`), which is what a search names and a read prints.

    python3 evals/builds/mem0_ingest.py docs --out <dir> [--base <ws-*.tar.gz> --base-sha256 <sha>
        --base-collections a,b] [--records <records.jsonl> --collection-prefix <p> [--collection-field fold]]
    python3 evals/builds/mem0_ingest.py episodes --out <dir> --vlm-base http://127.0.0.1:<shim>/api/v1 [--workers 12]
    python3 evals/builds/mem0_ingest.py add --out <dir> [--workers 16]
    python3 evals/builds/mem0_ingest.py export --out <dir>

Each step resumes where it stopped. `export` reads back every memory of the build's collections (memories.jsonl.gz)
and writes summary.json with the sha256 of what mem0 holds: the Platform has no snapshots, so a run checks its
collections still hold those memories (their count) before it starts.
"""
import argparse
import concurrent.futures as cf
import gzip
import hashlib
import json
import os
import sys
import tarfile
import threading
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
sys.path = [p for p in sys.path if os.path.abspath(p or ".") != HERE]
sys.path.insert(0, ROOT)
from evals import mem0_platform as M  # noqa: E402

RESOURCES = "ws/viking/default/resources/"
OPUS = "anthropic/claude-opus-5.5"
PART_CHARS = 8000          # a longer document goes to mem0 in parts, split at line ends
EPISODE_SYSTEM = (
    "You write up one practice run of an AI agent, from its record, as an episode for a memory system that later "
    "agents doing similar tasks will search. Write what happened, in plain prose: the task as given; what the agent "
    "did, step by step where it mattered (what it looked at, ran or queried, and what it found); what it answered or "
    "reported; and how the grader judged it, with the grader's reason. Keep the specific names, values, queries, "
    "commands, paths and errors that someone searching later would need. Say only what the record shows: add no "
    "advice, lessons or judgement of your own. At most 500 words.")
LOCK = threading.Lock()


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def safe(name):
    return "".join(c if c.isalnum() or c in "-_." else "_" for c in name)


def run_text(r):
    """One practice run as a document: evals/builds/openviking_runs_ingest.py's run_text, word for word."""
    graded = "right (+1)" if r["reward"] > 0 else "wrong (-1)"
    return (f"# Practice run {r['id']}\n\n## Task\n\n{r['task'].strip()}\n\n## Outcome\n\n{str(r['outcome']).strip()}\n\n"
            f"Graded: {graded}. Grader's reason: {str(r['reason']).strip()}\n\n## What the agent did\n\n"
            f"{str(r['trace']).strip()}\n")


def parts(text, limit=PART_CHARS):
    """The text in pieces of at most `limit` characters, cut at line ends where it can be."""
    out, cur = [], ""
    for line in text.splitlines(keepends=True):
        while len(line) > limit:
            if cur:
                out.append(cur)
                cur = ""
            out.append(line[:limit])
            line = line[limit:]
        if len(cur) + len(line) > limit:
            out.append(cur)
            cur = ""
        cur += line
    if cur.strip():
        out.append(cur)
    return out or [text]


def jl(path):
    if not os.path.exists(path):
        return []
    op = gzip.open if path.endswith(".gz") else open
    with op(path, "rt") as f:
        return [json.loads(l) for l in f if l.strip()]


def append(path, row):
    with LOCK, open(path, "a") as f:
        f.write(json.dumps(row) + "\n")


def docs_cmd(a):
    out = a.out
    path = os.path.join(out, "docs.jsonl.gz")
    if os.path.exists(path):
        raise SystemExit(f"{path} exists: a build's documents are made once")
    os.makedirs(out, exist_ok=True)
    rows, made = [], {"collections": {}}
    if a.base:
        if sha256(a.base) != a.base_sha256:
            raise SystemExit(f"{a.base} isn't the pinned base")
        want = set(a.base_collections.split(","))
        with tarfile.open(a.base) as t:
            for m in t.getmembers():
                if not m.isfile() or not m.name.startswith(RESOURCES):
                    continue
                rel = m.name[len(RESOURCES):]
                c = rel.split("/", 1)[0]
                if c not in want or any(p.startswith(".") for p in rel.split("/")):
                    continue
                text = t.extractfile(m).read().decode("utf-8", errors="replace")
                rows.append({"doc": rel, "collection": c, "kind": "source", "text": text})
        made["base"] = {"archive": os.path.basename(a.base), "sha256": a.base_sha256}
        missing = want - {r["collection"] for r in rows}
        if missing:
            raise SystemExit(f"the base holds no files in {sorted(missing)}")
    if a.records:
        seen = set()
        for r in jl(a.records):
            c = a.collection_prefix + (f"-{safe(str(r[a.collection_field]))}" if a.collection_field else "")
            doc = f"{c}/{safe(str(r['id']))}"
            assert doc not in seen, f"two runs named {doc}"
            seen.add(doc)
            rows.append({"doc": doc, "collection": c, "kind": "run", "text": run_text(r), "reward": r["reward"]})
        made["records"] = {"file": a.records, "sha256": sha256(a.records), "n": len(seen)}
    rows.sort(key=lambda r: r["doc"])
    for r in rows:
        made["collections"].setdefault(r["collection"], {"kind": r["kind"], "docs": 0})["docs"] += 1
    assign(rows, made)
    with gzip.open(path, "wt") as f:
        for r in rows:
            f.write(json.dumps(r) + "\n")
    made["docs_sha256"] = sha256(path)
    with open(os.path.join(out, "docs.json"), "w") as f:
        json.dump(made, f, indent=1)
    print(json.dumps(made, indent=1))


def n_inputs(r):
    return 1 if r["kind"] == "run" else len(parts(r["text"]))


def assign(rows, made):
    """Each document's mem0 user id: a collection's documents in path order, about M.SHARD inputs to a user id."""
    by = {}
    for r in rows:
        by.setdefault(r["collection"], []).append(r)
    for c, rs in by.items():
        k = n = 0
        for r in rs:
            if n >= M.SHARD:
                k, n = k + 1, 0
            r["uid"] = M.user_id(c, k)
            n += n_inputs(r)
        made["collections"][c]["shards"] = k + 1
        made["collections"][c]["inputs"] = sum(n_inputs(r) for r in rs)
    made["shard_inputs"] = M.SHARD


def shard_cmd(a):
    """Give an existing build's documents their user ids (builds made before sharding), keeping everything else."""
    path = os.path.join(a.out, "docs.jsonl.gz")
    rows = jl(path)
    made = json.load(open(os.path.join(a.out, "docs.json")))
    assign(rows, made)
    with gzip.open(path, "wt") as f:
        for r in rows:
            f.write(json.dumps(r) + "\n")
    made["docs_sha256"] = sha256(path)
    with open(os.path.join(a.out, "docs.json"), "w") as f:
        json.dump(made, f, indent=1)
    print(json.dumps({c: (v["docs"], v["inputs"], v["shards"]) for c, v in made["collections"].items()}))


def opus(base, model, text, effort=None):
    body = {"model": model, "messages": [{"role": "system", "content": EPISODE_SYSTEM}, {"role": "user", "content": text}]}
    if effort:
        body["reasoning_effort"] = effort
    for i in range(8):
        req = urllib.request.Request(base.rstrip("/") + "/chat/completions", data=json.dumps(body).encode(),
                                     method="POST", headers={"Content-Type": "application/json",
                                                             "Authorization": "Bearer claude-shim"})
        try:
            with urllib.request.urlopen(req, timeout=1800) as r:
                d = json.load(r)
            reply = (d["choices"][0]["message"].get("content") or "").strip()
            if reply:
                return reply, d.get("usage") or {}, d.get("model")
        except urllib.error.HTTPError as e:
            wait = float(e.headers.get("Retry-After") or 0) or min(600, 30 * 2 ** i)
            print(f"  shim HTTP {e.code}; again in {wait:.0f} s", flush=True)
            time.sleep(wait)
            continue
        except OSError as e:
            print(f"  shim {type(e).__name__}; again", flush=True)
        time.sleep(min(300, 10 * 2 ** i))
    raise RuntimeError("the shim gave no episode after 8 tries")


def episodes_cmd(a):
    path = os.path.join(a.out, "episodes.jsonl")
    done = {r["doc"] for r in jl(path)}
    todo = [r for r in jl(os.path.join(a.out, "docs.jsonl.gz")) if r["kind"] == "run" and r["doc"] not in done]
    print(f"{len(done)} episodes written, {len(todo)} to write with {a.model}", flush=True)
    t0, n = time.time(), [0]

    def one(r):
        ep, usage, answered = opus(a.vlm_base, a.model, r["text"], a.effort)
        append(path, {"doc": r["doc"], "episode": ep, "model": a.model, "answered_by": answered, "usage": usage})
        n[0] += 1
        if n[0] % 25 == 0:
            print(f"  {n[0]}/{len(todo)} ({round(time.time() - t0)} s)", flush=True)

    with cf.ThreadPoolExecutor(a.workers) as ex:
        for f in cf.as_completed([ex.submit(one, r) for r in todo]):
            f.result()
    print(f"episodes: {len(jl(path))}", flush=True)


def inputs(out, kinds=("source", "run")):
    """What mem0 is given: (doc, part, collection, kind, text) for every document, a run as its Opus episode."""
    eps = {r["doc"]: r["episode"] for r in jl(os.path.join(out, "episodes.jsonl"))}
    for r in jl(os.path.join(out, "docs.jsonl.gz")):
        if r["kind"] not in kinds:
            continue
        if r["kind"] == "run":
            if r["doc"] not in eps:
                raise SystemExit(f"no episode for {r['doc']}: run `episodes` first")
            yield r["doc"], 0, r["collection"], r["kind"], r["uid"], eps[r["doc"]]
        else:
            for k, p in enumerate(parts(r["text"])):
                yield r["doc"], k, r["collection"], r["kind"], r["uid"], p


def add_cmd(a):
    """Add every input once, then wait for mem0 to process them all; a failed one is added again (3 tries)."""
    mem = M.Mem0()
    path = os.path.join(a.out, "adds.jsonl")
    items = {(d, k): (c, kind, u, t) for d, k, c, kind, u, t in inputs(a.out, a.kinds.split(","))}
    for attempt in range(3):
        log = jl(path)
        last = {}
        for r in log:
            last[(r["doc"], r["part"])] = r
        todo = [key for key in items if key not in last or last[key].get("status") == "FAILED"]
        print(f"attempt {attempt + 1}: {len(items)} inputs, {len(todo)} to add", flush=True)

        def one(key):
            c, kind, uid, text = items[key]
            ev = mem.add(text, uid, {"doc": key[0], "part": key[1], "kind": kind, "collection": c})
            append(path, {"doc": key[0], "part": key[1], "collection": c, "uid": uid, "event": ev, "status": "QUEUED"})

        with cf.ThreadPoolExecutor(a.workers) as ex:
            for f in cf.as_completed([ex.submit(one, key) for key in todo]):
                f.result()
        # wait: every input's latest event done
        while True:
            last = {}
            for r in jl(path):
                last[(r["doc"], r["part"])] = r
            pending = [r for key, r in last.items() if key in items and r.get("status") not in ("SUCCEEDED", "FAILED")]
            if not pending:
                break
            # a user id processes its adds in order, so only its oldest few can have finished since the last look
            ahead, firsts = {}, []
            for r in pending:
                if ahead.get(r.get("uid"), 0) < 3:
                    ahead[r.get("uid")] = ahead.get(r.get("uid"), 0) + 1
                    firsts.append(r)

            def poll(r):
                e = mem.event(r["event"]) or {}
                st = e.get("status")
                if st in ("SUCCEEDED", "FAILED"):
                    n = sum(1 for x in (e.get("results") or []) if x.get("event") == "ADD")
                    append(path, {**{k: r[k] for k in ("doc", "part", "collection", "uid", "event")}, "status": st,
                                  "added": n, "error": e.get("error")})

            with cf.ThreadPoolExecutor(min(4, a.workers)) as ex:   # polling counts against the rate limit too
                list(ex.map(poll, firsts))
            print(f"  {len(pending)} still processing ({time.strftime('%H:%M:%S')})", flush=True)
            time.sleep(60)
        failed = [k for k, r in last.items() if k in items and r["status"] == "FAILED"]
        if not failed:
            break
        print(f"  {len(failed)} failed: {failed[:5]}", flush=True)
    mine = [r for k, r in last.items() if k in items]
    print(json.dumps({"inputs": len(items), "failed": sum(r["status"] == "FAILED" for r in mine),
                      "memories_added": sum(r.get("added") or 0 for r in mine)}), flush=True)


def export_cmd(a):
    mem = M.Mem0()
    made = json.load(open(os.path.join(a.out, "docs.json")))
    rows, counts, uids = [], {}, {}
    for r in jl(os.path.join(a.out, "docs.jsonl.gz")):
        uids.setdefault(r["collection"], set()).add(r["uid"])
    for c in sorted(uids):
        for u in sorted(uids[c]):
            ms = mem.memories(u)
            counts[u] = len(ms)
            rows += [{"id": m["id"], "collection": c, "uid": u, "memory": m.get("memory"),
                      "metadata": m.get("metadata"), "created_at": m.get("created_at")} for m in ms]
    rows.sort(key=lambda r: (r["collection"], (r["metadata"] or {}).get("doc") or "", r["id"]))
    path = os.path.join(a.out, "memories.jsonl.gz")
    with gzip.GzipFile(path, "wb", mtime=0) as f:
        for r in rows:
            f.write((json.dumps(r, sort_keys=True) + "\n").encode())
    docs = {r["doc"] for r in jl(os.path.join(a.out, "docs.jsonl.gz"))}
    with_mem = {(r["metadata"] or {}).get("doc") for r in rows}
    eps = jl(os.path.join(a.out, "episodes.jsonl"))
    summary = {**made, "user_ids": {c: sorted(v) for c, v in uids.items()}, "memories": counts,
               "memories_sha256": sha256(path), "docs_without_memories": len(docs - with_mem),
               "episodes": {"n": len(eps), "model": OPUS if eps else None,
                            "tokens_in": sum((e.get("usage") or {}).get("prompt_tokens") or 0 for e in eps),
                            "tokens_out": sum((e.get("usage") or {}).get("completion_tokens") or 0 for e in eps)},
               "exported_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
    with open(os.path.join(a.out, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
    print(json.dumps(summary, indent=1))


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    d = sub.add_parser("docs")
    d.add_argument("--out", required=True)
    d.add_argument("--base")
    d.add_argument("--base-sha256")
    d.add_argument("--base-collections")
    d.add_argument("--records")
    d.add_argument("--collection-prefix")
    d.add_argument("--collection-field")
    e = sub.add_parser("episodes")
    e.add_argument("--out", required=True)
    e.add_argument("--vlm-base", required=True)
    e.add_argument("--model", default=OPUS)
    e.add_argument("--effort", help="the shim's default (medium) unless given")
    e.add_argument("--workers", type=int, default=12)
    s = sub.add_parser("add")
    s.add_argument("--out", required=True)
    s.add_argument("--workers", type=int, default=16)
    s.add_argument("--kinds", default="source,run", help="source, run or both: sources can go in before the episodes")
    h = sub.add_parser("shard")
    h.add_argument("--out", required=True)
    x = sub.add_parser("export")
    x.add_argument("--out", required=True)
    a = ap.parse_args()
    {"docs": docs_cmd, "episodes": episodes_cmd, "add": add_cmd, "shard": shard_cmd, "export": export_cmd}[a.cmd](a)


if __name__ == "__main__":
    main()
