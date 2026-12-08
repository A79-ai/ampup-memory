"""mem0 builds: a mem0 open source store (the mem0ai library, self-hosted), every model call through OpenRouter.

The store is made once by the τ² harness's scripts/mem0_oss_ingest.py (taubench with the spec's `mem0.patch`
applied): each document added with infer=True, so mem0's LLM extracts its memories and its embedder embeds them. The
store is a folder (Qdrant on disk, mem0's SQLite history, `mem0_build.json`) made at STORES/mem0-<id>, archived beside
it as STORES/mem0-<id>.tar.gz with its sha256 in the manifest, and copied to its durable URL by `evals build`
(memstore.upload). A VM unpacks its copy at the same path (evals/remote.py), as for memstore's local stores.

Making it calls models, so it is a paid build (evals.builds.calls_models): made once, and made again only with
`--rebuild --spend`. The ingest runs with OPENROUTER_API_KEY alone (from the environment, else the harness's .env),
stops once its calls cost more than the spec's `max_usd`, and records what they cost (OpenRouter's usage.cost) in the
manifest. A stopped ingest resumes where it stopped. Serving it calls only the embedder, once per query, through
OpenRouter (the `mem0_or` retrieval config; evals/adapters/tau2.py).
"""
import json
import os
import shutil
import subprocess
import tarfile

from evals import results as R
from evals.builds import memstore

STORES = memstore.STORES
DURABLE = memstore.DURABLE
SETTINGS = "mem0_build.json"
# The ingest's files that aren't the store: its progress and usage (kept in the archive), and mem0's home (not)
HOME = ".mem0"


def store_dir(bid):
    return os.path.join(STORES, f"mem0-{bid}")


def store_tar(bid):
    return os.path.join(STORES, f"mem0-{bid}.tar.gz")


def harness():
    """The τ² harness checkout the tau2-banking spec names."""
    from evals import specs
    h = specs.benchmark("tau2-banking")["harness"]["path"]
    return h if os.path.isabs(h) else os.path.join(R.ROOT, h)


def key(h=None):
    """OPENROUTER_API_KEY from the environment, else the harness's .env."""
    from evals.adapters.tau2 import dotenv
    k = os.environ.get("OPENROUTER_API_KEY") or dotenv(os.path.join(h or harness(), ".env")).get("OPENROUTER_API_KEY")
    if not k:
        raise SystemExit("a mem0 build calls its models through OpenRouter: no OPENROUTER_API_KEY here or in the "
                         "harness's .env")
    return k


def patched(s, h=None):
    """Whether the harness has the spec's patch applied (`git apply --check -R`), so its ingest is the one the build
    id hashes."""
    h = h or harness()
    return subprocess.run(["git", "-C", h, "apply", "--check", "-R", os.path.join(R.ROOT, s["mem0"]["patch"])],
                          capture_output=True).returncode == 0


def ingest_command(s, bid, h, out):
    m = s["mem0"]
    settings = {"build": bid, "llm_config": m.get("llm_config") or {}, "user_id": m["user_id"],
                "collection": m["collection"]}
    return [os.path.join(h, ".venv", "bin", "python"), os.path.join(h, "scripts", "mem0_oss_ingest.py"),
            "--out", out, "--documents", os.path.join(R.ROOT, s["sources"]["documents"]["manifest"]),
            "--llm", m["llm"], "--embedder", m["embedder"], "--dims", str(m["dims"]),
            "--shards", str(m["shards"]), "--workers", str(m.get("workers", m["shards"])),
            "--max-usd", str(m["max_usd"]), "--settings", json.dumps(settings, sort_keys=True)]


def ingest_env(k):
    """The ingest's environment: no key but OpenRouter's, and mem0 quiet (no telemetry, no notices)."""
    from evals import keys
    return {**keys.scrub(dict(os.environ)), "OPENROUTER_API_KEY": k, "MEM0_TELEMETRY": "False"}


def make(s, bid, work, replace=False):
    """Make the store with the harness's ingest and archive it: what the manifest records."""
    h = harness()
    if not patched(s, h):
        raise SystemExit(f"{h} hasn't {s['mem0']['patch']} applied: apply it (and `uv sync --extra knowledge` there), "
                         "so the ingest is the one this build's id hashes")
    d = store_dir(bid)
    if os.path.exists(store_tar(bid)):
        if not replace:
            raise SystemExit(f"{store_tar(bid)} exists already: it is this build; pass --rebuild to make it again")
        os.unlink(store_tar(bid))
    if replace and os.path.exists(d):
        shutil.rmtree(d)
    os.makedirs(STORES, exist_ok=True)
    print(f"{s['ref']}: ingesting {s['sources']['documents']['manifest']} into {d} through OpenRouter "
          f"(stops past ${s['mem0']['max_usd']}; {(s.get('estimate') or '').strip()})", flush=True)
    r = subprocess.run(ingest_command(s, bid, h, d), cwd=h, env=ingest_env(key(h)))
    if r.returncode:
        raise SystemExit(f"the mem0 ingest stopped (exit {r.returncode}); `python -m evals build {s['ref']}` again "
                         "resumes it")
    with open(os.path.join(d, SETTINGS)) as f:
        made = json.load(f)["made"]
    if made["documents"] != s["mem0"].get("documents", made["documents"]):
        raise SystemExit(f"{d} holds {made['documents']} documents")
    shutil.rmtree(os.path.join(d, HOME), ignore_errors=True)
    with tarfile.open(store_tar(bid), "w:gz") as t:
        t.add(d, arcname=".")
    sha = memstore._sha(store_tar(bid))
    calls = made.get("model_calls") or []
    return {
        "store": {"kind": "mem0", "path": d, "archive": store_tar(bid), "sha256": sha,
                  "bytes": os.path.getsize(store_tar(bid)),
                  "url": f"{DURABLE}/{s['benchmark']}/mem0/{bid}-{sha[:8]}.tar.gz" if DURABLE else None},
        "made": {k: made[k] for k in ("documents", "memories", "documents_without_memories") if k in made},
        "cost": {"calls_models": True, "model_calls": [{**c, "via": "openrouter"} for c in calls],
                 "usd": made.get("usd"), "basis": made.get("basis")},
        "mem0ai": s["mem0"]["version"],
    }


def restore(m):
    """The store back at its path from its archive (here, else its durable copy), sha-checked."""
    return memstore.restore_local(m)


def store(m):
    """The store a run reads: the build's folder, here and on a VM (same path), with its settings checked."""
    d = m["store"]["path"]
    p = os.path.join(d, SETTINGS)
    if not os.path.exists(p):
        raise SystemExit(f"no mem0 store at {d}: `python -m evals build {m['build']}` restores it")
    with open(p) as f:
        got = json.load(f).get("build")
    if got != m["id"]:
        raise SystemExit(f"{d} is mem0 build {got}, not {m['id']}")
    return d
