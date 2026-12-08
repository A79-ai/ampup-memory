"""OpenViking builds: a workspace OpenViking indexed, restored from its archive and checked by its sha256.

OpenViking's index is an LLM summary of every file and folder plus their embeddings, so indexing the same
corpus again gives another index (another build). The archive is that index as it was made; its root is `ws/`.

Serving it needs OpenViking at the spec's version (`openviking-server`: OPENVIKING_SERVER, else
/opt/evals/bin/openviking-server on a VM, else on PATH). Every model call goes through OpenRouter: queries are
embedded with the index's own model there (`find` makes one embedding call and no other), with
OPENROUTER_API_KEY. An index that was embedded with OpenAI directly (the recorded openviking-arm-1 store) is
served with the same model through OpenRouter, which OpenViking accepts only with `allow_metadata_override`.
"""
import hashlib
import json
import os
import shutil
import subprocess
import tarfile
import tempfile
import time
import urllib.request

OPENROUTER = "https://openrouter.ai/api/v1"
VM_STORES = "/opt/evals/stores"            # where a VM unpacks each shipped store (evals/remote.py)
VLM = "openrouter/anthropic/claude-haiku-5.5"   # never called by `find`, but the server wants one configured


def _sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def server_binary():
    for b in (os.environ.get("OPENVIKING_SERVER"), "/opt/evals/bin/openviking-server", shutil.which("openviking-server")):
        if b and os.path.exists(b):
            return b
    raise SystemExit("no openviking-server: install OpenViking at the spec's version (uv tool install openviking==0.4.23)")


def version():
    cli = os.path.join(os.path.dirname(server_binary()), "openviking")
    r = subprocess.run([cli if os.path.exists(cli) else "openviking", "--version"], capture_output=True, text=True)
    return (r.stdout or r.stderr).strip().split()[-1] if r.returncode == 0 else None


def archive(s, work):
    """Where this spec's archive is kept on this machine (it travels to the VMs from here)."""
    return os.path.join(work, os.path.basename(s["workspace_archive"]["url"]))


def make(s, bid, work):
    a = s["workspace_archive"]
    have = version()
    if have != s["openviking"]["version"]:
        raise SystemExit(f"OpenViking {s['openviking']['version']} is needed, found {have}")
    tar = archive(s, work)
    if not (os.path.exists(tar) and _sha(tar) == a["sha256"]):
        # in one stream: gcloud's sliced download (files over 150 MB) hangs once the bytes are in on macOS, and
        # refuses an object composed by a parallel upload where it has no compiled crc32c
        env = {**os.environ, "CLOUDSDK_STORAGE_SLICED_OBJECT_DOWNLOAD_THRESHOLD": "0"}
        subprocess.run(["gcloud", "storage", "cp", a["url"], tar], check=True, capture_output=True, env=env)
    if _sha(tar) != a["sha256"]:
        raise SystemExit(f"{a['url']} isn't the archive the spec pins")
    dest = os.path.join(work, f"openviking-{bid}")
    if not os.path.isdir(os.path.join(dest, "ws")):
        with tarfile.open(tar) as t:
            t.extractall(dest, filter="data")
    return {"workspace_dir": f"openviking-{bid}/ws", "archive": a, "openviking": have}   # under the work dir


def workspace(m, work):
    """The build's workspace here: a VM's unpacked copy (evals/remote.py), else the one restored in `work`."""
    if os.environ.get("EVALS_ON_VM") == "1":
        return os.path.join(VM_STORES, f"openviking-{m['id']}", "ws")
    return os.path.join(work, m["workspace_dir"])


def key():
    k = os.environ.get("OPENROUTER_API_KEY")
    if not k:
        raise SystemExit("OpenViking embeds its queries through OpenRouter: set OPENROUTER_API_KEY")
    return k


def config(s, ws, port, api_key, embed_via=None):
    """The server's config: OpenRouter for the query embeddings (the index's own model) and the unused VLM.
    `embed_via`: an OpenAI-compatible pass-through to OpenRouter for the embeddings (a meter that logs each call's
    charge, orca-bench/runs/ampup-goal-1/tools/meter.py), in place of OpenRouter itself."""
    e = s["openviking"]["embedding"]
    legacy = e.get("api_base") != OPENROUTER   # embedded with OpenAI directly: the same model, through OpenRouter
    dense = {"provider": "openai", "model": f"openai/{e['model']}" if legacy else e["model"],
             "api_base": embed_via or OPENROUTER, "api_key": api_key, "dimension": e["dimension"]}
    embedding = {"dense": dense, **({"allow_metadata_override": True} if legacy else {})}
    return {"server": {"host": "127.0.0.1", "port": port, "auth_mode": "dev"},
            "storage": {"workspace": ws},
            "embedding": embedding,
            "vlm": {"provider": "litellm", "model": (s["openviking"].get("vlm") or {}).get("model", VLM),
                    "api_key": api_key, "max_retries": 2}}


class Server:
    """openviking-server over a workspace on 127.0.0.1:<port>. Its config holds the key, so it and the log stay in
    a private temporary folder, never in a session's."""

    def __init__(self, s, ws, port, api_key=None, timeout=300, embed_via=None):
        if not os.path.isdir(ws):
            raise SystemExit(f"no OpenViking workspace at {ws}")
        self.url = f"http://127.0.0.1:{port}"
        self.dir = tempfile.mkdtemp(prefix="evals-ov-")
        path = os.path.join(self.dir, "ov.conf")
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        os.write(fd, json.dumps(config(s, ws, port, api_key or key(), embed_via)).encode())
        os.close(fd)
        self.log = open(os.path.join(self.dir, "server.log"), "w")
        self.proc = subprocess.Popen([server_binary(), "--config", path], stdout=self.log, stderr=self.log,
                                     start_new_session=True)
        t0 = time.time()
        while True:
            try:
                urllib.request.urlopen(self.url + "/health", timeout=2)
                return
            except OSError:
                if self.proc.poll() is not None or time.time() - t0 > timeout:
                    self.log.flush()
                    tail = open(self.log.name, errors="replace").read()[-1500:]
                    self.close()
                    raise SystemExit(f"openviking-server didn't come up on {self.url}:\n{tail}")
                time.sleep(1)

    def count(self, collection):
        """How many entries the collection's top folder holds (one folder per document)."""
        q = urllib.request.quote(collection, safe="")
        with urllib.request.urlopen(f"{self.url}/api/v1/fs/ls?uri={q}&limit=10000", timeout=60) as r:
            return len(json.load(r).get("result") or [])

    def experiences(self, account, user):
        """The experiences a learned build's fold account holds: the names of the `.md` files OpenViking's trainer wrote
        under viking://user/<user>/memories/experiences in that account (evals/builds/openviking_learned_tau2_lme.py)."""
        uri = urllib.request.quote(f"viking://user/{user}/memories/experiences", safe="")
        req = urllib.request.Request(f"{self.url}/api/v1/fs/ls?uri={uri}&limit=10000",
                                     headers={"X-OpenViking-Account": account, "X-OpenViking-User": user})
        with urllib.request.urlopen(req, timeout=60) as r:
            body = json.load(r)
        if body.get("has_more"):
            raise SystemExit(f"OpenViking listed only part of {account}'s experiences")
        names = [e["uri"].rstrip("/").rsplit("/", 1)[-1] for e in body.get("result") or [] if not e.get("isDir")]
        return sorted(n for n in names if n.endswith(".md") and not n.startswith("."))

    def find(self, query, collection, limit=10):
        req = urllib.request.Request(self.url + "/api/v1/search/find", method="POST",
                                     data=json.dumps({"query": query, "target_uri": collection, "limit": limit}).encode(),
                                     headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=120) as r:
            return (json.load(r).get("result") or {}).get("resources") or []

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=30)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        self.log.close()
        shutil.rmtree(self.dir, ignore_errors=True)
