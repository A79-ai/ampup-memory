"""ORCA-bench: one incident task, one arm, one Harbor trial with terminus-2 on the bench VM (EV3).

Each task runs as its own Harbor job, so arms can be interleaved task by task, as the runner asks. For each one:
1. The arm's task package is made on the VM from the public package in `harness.tasks`, with the recorded
   runs' own script (orca-bench/scripts/make_arm_tasks.py). A memory arm's files come from its pinned build
   and go to /app/memory, with the same pointer section in instruction.md as memory-arms-1. Every arm,
   `none` included, installs tmux and asciinema in its image (--preinstall-tmux), as the memory arms did,
   so a setup failure there can't favour one arm.
2. Harbor runs it with the model spec's agent settings and the benchmark's step cap (`max_turns`), as
   orca-bench/scripts/vm/run_arms.sh ran the recorded arms. Its only key is OPENROUTER_API_KEY, read from the orca
   pool's secret file (`key_file`, shipped over ssh), with every other key-like variable unset (evals.keys); nothing
   sources the image's /opt/orca/.env.full. The in-container judge calls nothing when grading comes after the run
   (`judge: {via: codex}`), and otherwise goes through OpenRouter with that key.
3. A trial whose in-container judge call failed is judged again from its saved report with the task's own
   script (orca-bench/scripts/rejudge_errors.py), as the benchmark's retry rule says: rejudge on a judge
   error only.
4. The trial's result, verdict and trajectory are copied back to the session folder,
   trials/<arm>/run<k>/<trial>/, the same files the recorded runs keep, with keys redacted as theirs are. The
   row is read from them the way `python -m evals import orca` reads a recorded trial.

A trial that never reached a verdict raises InfraError: a setup failure (a Docker pull, tmux) or a judge
that failed twice. So does one the agent's model calls ended (terminus-2 gave up on an APIError: OpenRouter's 402
or 429, a DNS failure), however far it got: its report is empty or partial, and grading it would score the
infrastructure, not the arm (trial_failure). The runner retries it, per the benchmark's retry rule; one that still
fails is a failed row, never graded. A graded trial is never rerun.

On a bench VM itself (a run split across VMs, evals.remote, sets EVALS_ON_VM=1), the same commands run on that VM
directly instead of over ssh.

The VM must be running; the adapter refuses to start it. Start it with
`gcloud compute instances start <vm> --project <project> --zone <zone>`, and stop it the same way when the
session is done. Preflight cancels any shutdown a recorded job scheduled and sets a backstop instead. Under --dry-run
preflight only checks the specs: it runs nothing on the VM (no ssh, sudo or shutdown).

A file arm can instead be served as a command (`serve: {command, insert}`): its build holds one file per task,
`<task>.md`, and the task's image gets a `<command>` that prints that task's file, with the arm's `insert` section
in instruction.md telling the agent to run it. memstore-advice is served this way: each file is what memstore's
get_advice answered for the task's question (orca-bench/runs/advice-1).

A served arm (memstore-raw, openviking, ampup-nogoal, ampup-goal) searches a build served on the VM, through a read-only gateway
the task containers reach as kb.internal (`--extra-host kb.internal:host-gateway`), with the gateway's `kb_search`
and `kb_read` in the image and its section in instruction.md (`serve: {gateway, port, bin, insert}`), as
memstore-arm-1 and openviking-arm-1 ran. It runs only on a VM of a run split across VMs (evals.remote ships each
VM its copy of the build). Each shard's preflight brings up, unless they're up already (a preempted VM's shard
runs it again):
- a memstore build (a `serve --local` store, unpacked at the path it was made at): `memstore serve <scope> --local`
  in an ubuntu:24.04 container (the binary needs glibc 2.38; the disk is Ubuntu 22.04), one per store, with the
  serving environment that calls no model (evals.builds.memstore.SERVE_ENV), on 127.0.0.1;
- an OpenViking build: `openviking-server` on 127.0.0.1, embedding queries through OpenRouter (`key_file`'s key);
- each arm's gateway, its requests logged to the session folder's kb/<arm>-<vm>.jsonl.
An arm can also add a per-task command beside its gateway (`advice: {kind: files, path, sha256, command, insert}`):
ampup-goal and ampup-nogoal are memstore-raw's search plus `get_advice`. Their -passages versions and the notes-only
and procedures-only arms (orca-bench/runs/ampup-split-1) search passages only (`serve.mode: passages`), as long as
the openviking arm's answers.
- a Mem0 Platform build (mem0-runs-f1, -f2: `build: {kind: mem0}` over a `system: mem0-platform` spec): no server, the
  store is hosted. Preflight checks it still holds the memories its build pinned (evals/builds/mem0_hosted.py check),
  then starts the gateway over the build's docs.jsonl.gz (evals.remote ships it) with the mem0 key in a file
  (evals.remote.other_secrets). No OpenRouter model is called for it.

A model can run its shim on each VM (`shim_on_vm` in evals/models.yaml: haiku55-sub-orca) instead of the laptop's
behind a tunnel, so a run can use more VMs than one laptop's `claude -p` processes can serve. Preflight installs Claude
Code at the version the spec pins in its own home (CLAUDE_HOME), starts evals/claude_shim.py on 127.0.0.1:<port> with
the subscription's OAuth token (shipped over ssh by evals.remote.other_secrets) in that process's environment alone,
and stops the run unless the shim answers one tiny call. The shim logs each call (tokens, API-equivalent cost, no
prompts) to the session folder's transport/claude-shim-<vm>.jsonl, which comes back with the shard's results, and it
is stopped when the shard ends (`close`).
"""
import glob
import hashlib
import io
import json
import os
import re
import shlex
import subprocess
import tarfile
import threading
import time
import urllib.error
import urllib.request

from evals import infra
from evals import keys
from evals import results as R
from evals import specs
from evals.adapters import Adapter, InfraError
from evals.importers import orca as importer

SCRIPTS = os.path.join(R.ROOT, "orca-bench", "scripts")
MAKE_TASKS = os.path.join(SCRIPTS, "make_arm_tasks.py")
REJUDGE = os.path.join(SCRIPTS, "rejudge_errors.py")
JUDGE = os.path.join(SCRIPTS, "judge_codex.py")
DEAD = "http://127.0.0.1:9/v1"   # where the in-run verifier's judge points when grading comes after the run
# What a trial keeps, as the recorded runs keep it: no recording, pane or oracle files.
KEEP = ["result.json", "config.json", "trial.log", "exception.txt", "agent/trajectory.json",
        "verifier/reward.json", "verifier/reward-details.json", "verifier/report.md",
        "rejudge/reward.json", "rejudge/reward-details.json",
        # Claude Code as the agent: its stream-json log, and its config folder's project (the session transcript, with
        # the memory it loaded, and its auto-memory folder as the trial left it)
        "agent/claude-code.txt", "agent/sessions/projects"]
POLL_S = 30
LAUNCH_GAP_S = 20             # between two trials' starts on one VM (Orca.pace)
TIMEOUT_S = 2 * 3600          # a trial is capped by max_turns; this only catches a job that hangs
BACKSTOP_MIN = 720            # the VM shuts itself down this long after the last preflight
OPENROUTER = "https://openrouter.ai/api/v1"   # every model call goes through it, the judge's included
NOT_ON_THE_VM = ("its memory is served on a VM of a run split across VMs, where each VM has its copy of the build "
                 "(python -m evals run ... --on vm)")
MEMSTORE_IMAGE = "ubuntu:24.04"   # the Linux memstore binary needs glibc 2.38+; the ORCA disk is Ubuntu 22.04
VM_MEMSTORE = "/opt/evals/memstore"
VM_BIN = "/opt/evals/bin"
VM_REPO = "/opt/evals/harness"   # the repo's copy on a VM of a run split across VMs (evals.remote.WORK/harness)
CLAUDE_MEMORY = "/opt/claude-memory"   # a claude_memory arm's folder in the image, seeded into Claude Code's memory
CLAUDE_TOKEN_REL = ".evals-secrets/claude-oauth-token"   # evals.remote.CLAUDE_TOKEN, where it ships the subscription's token
CLAUDE_HOME = "/opt/evals/claude-code"   # a VM's Claude Code for its shim (`shim_on_vm`): its own HOME, nobody's config
CLAUDE_INSTALL = "https://claude.ai/install.sh"   # Claude Code's native installer, which takes the version to install
# A few searches every served arm answers before the first trial: they warm it up, and the manifest records what
# they returned, so a VM's answers can be compared with the laptop's (Linux and macOS embed on different CPUs).
PROBES = ["checkout service payment errors", "feature flag that makes the ad service fail",
          "kafka consumer lag in the accounting service", "how is the product catalog loaded",
          "recommendation service cache settings"]


def redact_token(trial):
    """The subscription token is in a Claude Code agent's environment, so the agent could print it: any kept file that
    holds it gets it replaced, before anything else reads the trial."""
    f = os.path.expanduser(os.environ.get("EVALS_CLAUDE_TOKEN_FILE", ""))
    token = open(f).read().strip() if f and os.path.isfile(f) else ""
    if on_vm():
        tf = f"{VM_REPO}/{CLAUDE_TOKEN_REL}"
        token = token or (open(tf).read().strip() if os.path.isfile(tf) else "")
    if len(token) < 20:
        return
    for root, _, files in os.walk(trial):
        for n in files:
            p = os.path.join(root, n)
            try:
                b = open(p, "rb").read()
            except OSError:
                continue
            if token.encode() in b:
                open(p, "wb").write(b.replace(token.encode(), b"<redacted>"))


def redact(path):
    """Harbor's config.json and result.json mask a key only partly (`sk-a****xyz`); the recorded runs keep
    `<redacted>`."""
    def walk(v):
        if isinstance(v, dict):
            return {k: "<redacted>" if isinstance(x, str) and re.search(r"KEY|TOKEN|SECRET", k, re.I) else walk(x)
                    for k, x in v.items()}
        if isinstance(v, list):
            return [walk(x) for x in v]
        return v
    if os.path.exists(path):
        with open(path) as f:
            cfg = json.load(f)
        with open(path, "w") as f:
            json.dump(walk(cfg), f, indent=4)
            f.write("\n")


def judge_cost(trial, price=None):
    """What the judge's calls cost, from the usage the verifier saved (reward-details.json, and a re-judge's): the
    `cost` OpenRouter reports, else the tokens OpenAI's Responses API reports at the judge's list price (`price`, USD
    per million: in, out, cached_in). None when neither is there."""
    found = []

    def priced(u):
        if isinstance(u.get("cost"), (int, float)):
            return u["cost"]
        if not price or u.get("input_tokens") is None:
            return None
        cached = (u.get("input_tokens_details") or {}).get("cached_tokens") or 0
        return ((u["input_tokens"] - cached) * price["in"] + cached * price.get("cached_in", price["in"])
                + (u.get("output_tokens") or 0) * price["out"]) / 1e6

    def walk(v):
        if isinstance(v, dict):
            if isinstance(v.get("usage"), dict) and priced(v["usage"]) is not None:
                found.append(priced(v["usage"]))
            for x in v.values():
                walk(x)
        elif isinstance(v, list):
            for x in v:
                walk(x)
    # the re-judge's calls when there was one (the in-container judge's failed), else the verifier's
    names = ["rejudge/reward-details.json"] if os.path.exists(os.path.join(trial, "rejudge", "reward.json")) else []
    for name in names or ["verifier/reward-details.json"]:
        p = os.path.join(trial, name)
        if os.path.exists(p):
            try:
                walk(json.load(open(p)))
            except ValueError:
                pass
    return round(sum(found), 6) if found else None


def _sha(path):
    import hashlib
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def shim_reachable(model):
    """The model's api_base answers (the shim says 404 to a GET, and calls nothing), or the run stops: on a VM it is
    the laptop's evals/claude_shim.py through the reverse tunnel evals/remote.py keeps."""
    base = model["api_base"].split("/api/", 1)[0] + "/"
    try:
        urllib.request.urlopen(base, timeout=10)
    except urllib.error.HTTPError:
        return True
    except OSError as e:
        raise SystemExit(f"model {model['name']}: {model['api_base']} isn't reachable ({e}): the laptop's "
                         "evals/claude_shim.py and this VM's tunnel to it (evals/remote.py) must be up")
    return True


def install_claude_sh(version):
    """Bash that installs Claude Code `version` in CLAUDE_HOME with its native installer, unless it is there already,
    and fails unless that version answers. Its own HOME, so the shim's `claude` reads no one's config."""
    q = shlex.quote
    have = (f"HOME={CLAUDE_HOME} DISABLE_AUTOUPDATER=1 {CLAUDE_HOME}/.local/bin/claude --version 2>/dev/null "
            "| awk '{print $1}'")
    return "\n".join([
        "set -euo pipefail",
        f"if [ \"$({have})\" != {q(version)} ]; then",
        f"  mkdir -p {CLAUDE_HOME}",
        f"  curl -fsSL {CLAUDE_INSTALL} | HOME={CLAUDE_HOME} bash -s {q(version)} >/dev/null",
        "fi",
        f"[ \"$({have})\" = {q(version)} ] || "
        f"{{ echo \"Claude Code {version} didn't install in {CLAUDE_HOME}\" >&2; exit 1; }}",
        ""])


def shim_answers(model, timeout=300):
    """One tiny call to the model's shim, as terminus-2 makes its calls (litellm takes `openai/` off the name): the run
    stops here unless it is answered (a token the subscription refuses, a usage window used up, a `claude` that won't
    start), before any trial could fail on it. What came back: the reply's length and the call's usage."""
    name = model["llm"].split("/", 1)[1] if model["llm"].startswith("openai/") else model["llm"]
    body = {"model": name, "messages": [{"role": "user", "content": "Reply with the one word: ready"}]}
    req = urllib.request.Request(model["api_base"].rstrip("/") + "/chat/completions", data=json.dumps(body).encode(),
                                 method="POST", headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            got = json.load(r)
    except urllib.error.HTTPError as e:
        raise SystemExit(f"model {model['name']}: its shim on this VM answered a tiny call with HTTP {e.code}: "
                         f"{e.read().decode(errors='replace')[:300]}")
    except (OSError, ValueError) as e:
        raise SystemExit(f"model {model['name']}: its shim on this VM didn't answer a tiny call ({e})")
    reply = ((got.get("choices") or [{}])[0].get("message") or {}).get("content") or ""
    if not reply.strip():
        raise SystemExit(f"model {model['name']}: its shim on this VM answered a tiny call with no reply")
    return {"reply_chars": len(reply), "usage": got.get("usage")}


def on_vm():
    """True when this process runs on a bench VM itself, as a shard of a run split across VMs (evals.remote)."""
    return os.environ.get("EVALS_ON_VM") == "1"


def _metadata(key, default=None):
    """The GCE metadata server's value for this instance; `default` on a bench host that isn't a GCE VM."""
    import urllib.error
    import urllib.request
    req = urllib.request.Request(f"http://metadata.google.internal/computeMetadata/v1/instance/{key}",
                                 headers={"Metadata-Flavor": "Google"})
    try:
        with urllib.request.urlopen(req, timeout=5) as r:
            return r.read().decode().rsplit("/", 1)[-1]
    except (urllib.error.URLError, OSError):
        if default is None:
            raise
        return default


def _local_name(value):
    """The spec's VM name when it was set, else this host's name (EVALS_ON_VM=1 on a host outside GCE)."""
    import socket
    return value if value and not value.startswith("${") else socket.gethostname()


class Orca(Adapter):
    def __init__(self, bench, session_dir):
        super().__init__(bench, session_dir)
        self.h = bench["harness"]
        self.vm = dict(self.h["vm"])
        if on_vm():
            self.vm.update(name=_metadata("name", _local_name(self.vm.get("name"))),
                           zone=_metadata("zone", "local"))
        self.root = self.h["root"]
        self.evals = f"{self.root}/evals"   # what this adapter keeps on the VM
        self._memory = {}
        self._served = {}
        self._shim = None   # the model's shim on this VM, once preflight started it (`shim_on_vm`)
        self._pace, self._last_launch = threading.Lock(), 0.0

    # --- the VM

    def ssh(self, command, data=None, timeout=600, check=True):
        """Run a command on the VM; returns its stdout (bytes when `data` is bytes). Never under --dry-run."""
        if self.dry_run:
            raise SystemExit(f"--dry-run touches no host, so this didn't run on {self.vm['name']}: {command[:80]}")
        cmd = (["bash", "-c", command] if on_vm() else
               ["gcloud", "compute", "ssh", self.vm["name"], "--project", self.vm["project"], "--zone", self.vm["zone"],
                "--tunnel-through-iap", "--quiet", "--command", command])
        for attempt in range(4):   # gcloud's IAP tunnel drops a connection now and then (ssh exits 255, or 1 with
            try:                   # "gcloud info --run-diagnostics"): try again before calling the VM unreachable
                r = subprocess.run(cmd, input=data, capture_output=True, timeout=timeout)
            except subprocess.TimeoutExpired:
                raise InfraError(f"ssh to {self.vm['name']} timed out after {timeout} s: {command[:80]}")
            if on_vm() or r.returncode not in (1, 255) or b"run-diagnostics" not in r.stderr and r.returncode != 255:
                break
            time.sleep(15 * (attempt + 1))
        if check and r.returncode:
            err = r.stderr.decode(errors="replace").strip().splitlines()
            raise InfraError(f"ssh to {self.vm['name']} exited {r.returncode}: {(err or [''])[-1][-300:]}")
        return r.stdout

    def put(self, path, data):
        d = os.path.dirname(path)
        self.ssh(f"sudo mkdir -p {shlex.quote(d)} && sudo tee {shlex.quote(path)} >/dev/null", data=data)

    def state(self):
        if on_vm():
            return "RUNNING", _metadata("machine-type", "local")
        r = subprocess.run(["gcloud", "compute", "instances", "describe", self.vm["name"], "--project",
                            self.vm["project"], "--zone", self.vm["zone"], "--format",
                            "value(status,machineType.basename())"], capture_output=True, text=True)
        if r.returncode:
            raise SystemExit(f"can't read the VM {self.vm['name']}: {r.stderr.strip()[-300:]}")
        status, _, machine = r.stdout.strip().partition("\t")
        return status, machine

    # --- the one key

    def key_secret(self):
        """The orca pool's secret file (evals/vms.yaml), as a path in the repo: OPENROUTER_API_KEY alone."""
        from evals import remote
        pool = remote.config()["pools"].get((self.bench.get("remote") or {}).get("pool")) or {}
        got = pool.get("secrets") or []
        if len(got) != 1:
            raise SystemExit(f"{self.bench['name']}: its pool names {len(got)} secret files; it needs one, holding "
                             "OPENROUTER_API_KEY alone (evals/vms.yaml)")
        return got[0]

    def key_file(self):
        """Where OPENROUTER_API_KEY is on the VM: the pool's secret file, which evals.remote ships over ssh into the VM's
        copy of the repo. A run from the laptop on the bench VM puts it at the same path there (`ship_key`)."""
        return f"{VM_REPO}/{self.key_secret()}"

    def ship_key(self):
        """From the laptop: this machine's copy of the pool's secret file, over ssh to `key_file` on the bench VM,
        root's only. Refused if it holds any key but OPENROUTER_API_KEY."""
        local = os.path.join(R.ROOT, self.key_secret())
        if not os.path.isfile(local):
            raise SystemExit(f"no {self.key_secret()} here: the run's OPENROUTER_API_KEY goes to the VM from it")
        data = open(local, "rb").read()
        keys.check({self.key_secret(): data})
        q, kf = shlex.quote, self.key_file()
        self.ssh(f"sudo mkdir -p {q(os.path.dirname(kf))} && sudo sh -c {q('umask 077 && cat > ' + q(kf))}", data=data)

    def key_env(self):
        """Bash lines that leave OPENROUTER_API_KEY, from `key_file`, as the only key in the environment."""
        return "\n".join([keys.SCRUB_SH, "unset OPENAI_BASE_URL OPENAI_API_KEY",
                          f"export OPENROUTER_API_KEY={keys.read_sh(self.key_file())}"])

    # --- arms

    def files(self, arm):
        """The pinned folder of files an arm puts in the task (a file arm's build, or a served arm's advice), else None:
        {path, sha256}."""
        b = arm.get("build") or {}
        if b.get("kind") == "files":
            return b
        a = arm.get("advice")
        if a:
            if a.get("kind") != "files":
                raise SystemExit(f"arm {arm['name']}: its advice is `kind: files`, a folder of <task>.md")
            return a
        return None

    def memory(self, arm):
        """The VM folder holding a file arm's memory (or a served arm's advice files), uploaded once per content hash;
        None for none."""
        b = self.files(arm)
        if not b:
            if (arm.get("build") or {}).get("kind") not in (None,) and not self.served(arm):
                raise SystemExit(f"arm {arm['name']}: not run on ORCA-bench here yet: {NOT_ON_THE_VM}")
            return None
        if arm["name"] not in self._memory:
            got = specs.content_hash(b["path"])
            if b.get("sha256") and got != b["sha256"]:
                raise SystemExit(f"arm {arm['name']}: {b['path']} has changed since its spec pinned it")
            dst = f"{self.evals}/memory/{arm['name']}-{got[:12]}"
            if self.ssh(f"sudo cat {dst}/.sha256 2>/dev/null || true").decode().strip() != got:
                buf = io.BytesIO()
                with tarfile.open(fileobj=buf, mode="w:gz") as tf:
                    tf.add(specs.path(b["path"]), arcname=".")
                self.ssh(f"sudo rm -rf {dst} && sudo mkdir -p {dst} && sudo tar xzf - -C {dst} --no-same-owner",
                         data=buf.getvalue())
                self.put(f"{dst}/.sha256", got.encode())
            self._memory[arm["name"]] = dst
        return self._memory[arm["name"]]

    def claude_memory(self, arm):
        """Whether the arm's memory is Claude Code's own auto memory (`serve: {claude_memory: true}`): claude-memory."""
        return bool((arm.get("serve") or {}).get("claude_memory"))

    def memory_by_task(self, arm):
        """A file arm with a memory per task (`serve: {by_task: <json in the build>}`): {task: folder}, each folder of
        the build holding `memory/` (what goes to /app/memory) and `section.md` (what goes in instruction.md in place
        of the pointer); else None. claude-memory (orca-bench/runs/memory-vs-1) is served this way, one folder a fold."""
        name = (arm.get("serve") or {}).get("by_task")
        b = self.files(arm)
        if not name or not b:
            return None
        return json.load(open(os.path.join(specs.path(b["path"]), name)))

    def command(self, arm):
        """A per-task command printing the task's file: (command name, the arm's section's path on the VM), else None.
        A file arm names it in `serve: {command, insert}`; a served arm in `advice: {command, insert}`."""
        serve = arm.get("advice") if self.served(arm) else arm.get("serve")
        if not (serve or {}).get("command"):
            return None
        name = serve["command"]
        if not re.fullmatch(r"[a-z][a-z0-9_]*", name):
            raise SystemExit(f"arm {arm['name']}: a command is lower-case letters, digits and underscores: {name!r}")
        return name, f"{self.evals}/sections/{arm['name']}-{hashlib.sha256(self.section(arm)).hexdigest()[:12]}.md"

    def section(self, arm):
        """What the arm adds to instruction.md: its gateway's section, then its command's (bytes)."""
        parts = []
        sv = self.served(arm)
        if sv:
            parts.append(open(specs.path(sv["insert"]), "rb").read())
            if (arm.get("advice") or {}).get("insert"):
                parts.append(open(specs.path(arm["advice"]["insert"]), "rb").read())
        elif (arm.get("serve") or {}).get("insert"):
            parts.append(open(specs.path(arm["serve"]["insert"]), "rb").read())
        return b"\n\n".join(p.rstrip(b"\n") for p in parts) + b"\n" if parts else b""

    def served(self, arm):
        """How a served arm's build is served on the VM, else None (`serve.gateway`, evals.builds)."""
        b, sv = arm.get("build") or {}, arm.get("serve") or {}
        if b.get("kind") not in ("workspace", "openviking", "mem0"):
            return None
        if arm["name"] in self._served:
            return self._served[arm["name"]]
        from evals import builds
        from evals.builds import memstore
        for k in ("gateway", "port", "bin", "insert"):
            if not sv.get(k):
                raise SystemExit(f"arm {arm['name']}: a served arm names its gateway's `serve.{k}`")
        s = builds.spec(b["spec"])
        if b["kind"] == "mem0" and s["system"] != "mem0-platform":
            raise SystemExit(f"arm {arm['name']}: only a Mem0 Platform build (`system: mem0-platform`) is served on "
                             "ORCA-bench's VMs")
        m = builds.built(s)
        if not m:
            raise SystemExit(f"arm {arm['name']}: {b['spec']} hasn't been built (python -m evals build {b['spec']})")
        out = {"kind": b["kind"], "spec": s, "manifest": m, "gateway": sv["gateway"], "port": int(sv["port"]),
               "bin": sv["bin"], "insert": sv["insert"], "host": sv.get("host", "kb.internal:host-gateway")}
        if b["kind"] == "workspace":
            if not memstore.local(s):
                raise SystemExit(f"arm {arm['name']}: only a `serve --local` store (`store: local`) is served on a VM")
            corpus = sv.get("corpus") or {"raw": "orca-raw", "gofe": "orca-gofe", "passages": "orca-raw"}[sv["mode"]]
            st = m["store"]
            out.update(store=st["path"], scope=b["scope"], groups=sv.get("groups", "bench"), mode=sv["mode"],
                       ranking=sv.get("ranking") or {}, memstore_port=int(sv.get("memstore_port", 8090)),
                       episodes=os.path.join(st["path"], st["corpus"][corpus]))
        elif b["kind"] == "mem0":
            from evals.builds import mem0_hosted
            out.update(docs=mem0_hosted.vm_docs(m))
        else:
            from evals.builds import openviking
            out.update(workspace=os.path.join(openviking.VM_STORES, f"openviking-{m['id']}", "ws"),
                       ov_port=int(sv.get("ov_port", 1933)))
        self._served[arm["name"]] = out
        return out

    def calls_openrouter(self, arm):
        """Whether serving the arm calls OpenRouter: an OpenViking build (its query embeddings), or a memstore store that
        doesn't embed locally. A memstore `serve --local` store with MEMSTORE_EMBED=local, and a `files` advice folder
        printed by a command, call no model."""
        sv = self.served(arm)
        if not sv:
            return False
        if sv["kind"] == "mem0":
            return False
        if sv["kind"] != "workspace":
            return True
        return ((sv["spec"].get("memstore") or {}).get("env") or {}).get("MEMSTORE_EMBED") != "local"

    # --- serving on the VM (as root, on the VM itself)

    def _sh(self, script, timeout=900):
        if self.dry_run:
            raise SystemExit(f"--dry-run touches no host, so this didn't run on {self.vm['name']}: {script[:80]}")
        r = subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=timeout)
        if r.returncode:
            raise SystemExit(f"on {self.vm['name']}: {(r.stderr or r.stdout).strip()[-1500:]}")
        return r.stdout

    def _up(self, url, timeout=5):
        import urllib.request
        try:
            urllib.request.urlopen(url, timeout=timeout)
            return True
        except Exception as e:   # an HTTP error still means it's listening
            return hasattr(e, "code")

    def _wait(self, url, what, seconds=300):
        t0 = time.time()
        while not self._up(url):
            if time.time() - t0 > seconds:
                raise SystemExit(f"{what} didn't come up on {url} within {seconds} s")
            time.sleep(2)

    def start_memstore(self, sv):
        """One `memstore serve <scope> --local` per store, in a container, unless it is up already."""
        from evals.builds import memstore
        st, port = sv["store"], sv["memstore_port"]
        if not os.path.isdir(st):
            raise SystemExit(f"no store at {st} on {self.vm['name']} (evals.remote unpacks it there)")
        name = "evals-ms-" + re.sub(r"[^a-z0-9]+", "-", f"{sv['manifest']['id']}-{sv['scope']}".lower())
        url = f"http://127.0.0.1:{port}/"
        running = self._sh(f"docker inspect -f '{{{{.State.Running}}}}' {name} 2>/dev/null || true").strip() == "true"
        if not (running and self._up(url)):
            env = {**memstore.SERVE_ENV, "MEMSTORE_MODEL_DIR": f"{VM_MEMSTORE}/models"}
            q = shlex.quote
            self._sh(f"docker rm -f {name} >/dev/null 2>&1 || true; "
                     f"docker run -d --name {name} --restart unless-stopped --cpu-shares 16384 --network host "
                     f"-v {q(st)}:{q(st)} -v {VM_MEMSTORE}:{VM_MEMSTORE} "
                     # the image has no CA certificates, and memstore's HTTP client won't start without some
                     "-v /etc/ssl/certs:/etc/ssl/certs:ro -v /usr/share/ca-certificates:/usr/share/ca-certificates:ro "
                     + " ".join(f"-e {k}={q(v)}" for k, v in env.items())
                     + f" {MEMSTORE_IMAGE} {VM_MEMSTORE}/memstore serve {q(sv['scope'])} {port} {q(sv['groups'])} "
                     f"--local {q(st)} >/dev/null")
        self._wait(url, f"memstore serve --local {st}", 600)
        return {"container": name, "url": url[:-1], "image": MEMSTORE_IMAGE}

    def start_openviking(self, sv):
        """openviking-server over the VM's copy of the workspace, unless it is up already."""
        from evals.builds import openviking
        port, ws = sv["ov_port"], sv["workspace"]
        url = f"http://127.0.0.1:{port}"
        if not os.path.isdir(ws):
            raise SystemExit(f"no OpenViking workspace at {ws} on {self.vm['name']} (evals.remote unpacks it there)")
        if not self._up(url + "/health"):
            kf = self.key_file()
            key = keys.value(open(kf, "rb").read()) if os.path.isfile(kf) else None
            if not key:
                raise SystemExit(f"no OPENROUTER_API_KEY in {kf} (shipped over ssh) for OpenViking's query embeddings")
            d = f"/opt/evals/ov-{sv['manifest']['id']}"
            os.makedirs(d, mode=0o700, exist_ok=True)
            conf = os.path.join(d, "ov.conf")
            fd = os.open(conf, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            os.write(fd, json.dumps(openviking.config(sv["spec"], ws, port, key)).encode())
            os.close(fd)
            self._sh(f"setsid nohup {VM_BIN}/openviking-server --config {conf} >> {d}/server.log 2>&1 < /dev/null &")
        self._wait(url + "/health", "openviking-server", 300)
        return {"url": url, "workspace": ws}

    def start_gateway(self, arm, sv, backend):
        """The arm's read-only gateway on 0.0.0.0:<port>, its requests logged to the session folder."""
        import sys
        port = sv["port"]
        url = f"http://127.0.0.1:{port}/"
        log = os.path.join(self.session_dir, "kb", f"{arm['name']}-{self.vm['name']}.jsonl")
        os.makedirs(os.path.dirname(log), exist_ok=True)
        if not self._up(url):
            q = shlex.quote
            args = [sys.executable, specs.path(sv["gateway"]), "--port", str(port), "--log", log]
            if sv["kind"] == "workspace":
                args += ["--mode", sv["mode"], "--episodes", sv["episodes"], "--memstore", backend["url"],
                         "--ranking", json.dumps(sv["ranking"])]
            elif sv["kind"] == "mem0":   # the key's file, never the key: it reads it itself
                args += ["--docs", backend["docs"], "--key-file", self.mem0_key_file(), "--api", backend["api"]]
            else:
                args += ["--ov", backend["url"]]
            out = f"/opt/evals/gw-{arm['name']}.log"
            self._sh(f"setsid nohup nice -n -10 {' '.join(q(a) for a in args)} >> {out} 2>&1 < /dev/null &")
        self._wait(url, f"the {arm['name']} gateway", 60)
        return {"port": port, "log": R.rel(log), "gateway_sha256": _sha(specs.path(sv["gateway"]))}

    def probe(self, port):
        """What the gateway answers PROBES with: [query, hits, sha256 of the text]."""
        import urllib.parse
        import urllib.request
        out = []
        for q in PROBES:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/search?q={urllib.parse.quote(q)}", timeout=180) as r:
                text = r.read()
            hits = len(re.findall(rb"^\d+\. ", text, flags=re.M))
            out.append([q, hits, hashlib.sha256(text).hexdigest()[:16]])
        if not any(h for _, h, _ in out):
            raise SystemExit(f"the gateway on :{port} found nothing for any probe")
        return out

    def serve(self, arms):
        """Bring up every served arm's memory and gateway on this VM; returns what the manifest records."""
        stores, out = {}, {}
        for a in arms:
            sv = self.served(a)
            if not sv:
                continue
            if not on_vm():
                raise SystemExit(f"arm {a['name']}: {NOT_ON_THE_VM}")
            if sv["kind"] == "workspace":
                key = sv["store"]
                if key in stores and stores[key][0] != sv["scope"]:
                    raise SystemExit(f"arms read two scopes of the store {key}; one server serves one scope")
                if key not in stores:
                    stores[key] = (sv["scope"], self.start_memstore(sv))
                backend = stores[key][1]
            elif sv["kind"] == "mem0":
                backend = stores.get(sv["manifest"]["id"]) or self.check_mem0(sv)   # one check per build
                stores[sv["manifest"]["id"]] = backend
            else:
                backend = self.start_openviking(sv)
            gw = self.start_gateway(a, sv, backend)
            m = sv["manifest"]
            pin = ({"store": sv["store"], "archive_sha256": m["store"]["sha256"]} if sv["kind"] == "workspace"
                   else {"docs_sha256": m["docs"]["sha256"]} if sv["kind"] == "mem0"
                   else {"archive_sha256": m["archive"]["sha256"]})
            out[a["name"]] = {"build": sv["manifest"]["id"], "backend": backend, "gateway": gw, **pin,
                              "probe": self.probe(sv["port"])}
        return out

    def mem0_key_file(self):
        """Where the Mem0 Platform key is on the VM: evals.remote ships it over ssh (other_secrets), root's only."""
        from evals import remote
        return f"{VM_REPO}/{remote.MEM0_KEY}"

    def check_mem0(self, sv):
        """A Mem0 Platform build's preflight: its documents are on the VM (evals.remote unpacks and sha-checks them),
        and the hosted store holds the memories the build pinned, per collection (one cheap call per user id), or the
        run stops before its first trial."""
        from evals import mem0_platform
        from evals.builds import mem0_hosted
        m, kf = sv["manifest"], self.mem0_key_file()
        if not os.path.isfile(sv["docs"]):
            raise SystemExit(f"no {sv['docs']} on {self.vm['name']} (evals.remote ships a mem0 build's documents)")
        if not os.path.isfile(kf):
            raise SystemExit(f"no mem0 key at {kf} on {self.vm['name']} (evals.remote ships it over ssh)")
        mp = m["mem0_platform"]
        got = mem0_hosted.check(mp["memories"], mp["user_ids"], mem0_platform.Mem0(key_file=kf))
        return {"api": mp["api"], "docs": sv["docs"], "memories": got}

    def settings(self, model):
        """Harbor's agent arguments for a model spec, as run_arms.sh passed them, with the benchmark's step cap."""
        ak = []
        args = dict(model.get("llm_args") or {})
        # litellm's own arguments go to Harbor's LiteLLM through llm_kwargs: max_tokens, and allowed_openai_params,
        # without which its drop_params drops a reasoning_effort litellm doesn't know the model takes (Haiku 5.5's)
        llm_kwargs = {k: args.pop(k) for k in ("max_tokens", "allowed_openai_params", "api_key", "timeout")
                      if args.get(k)}
        for k, v in args.items():
            ak.append(f"{k}={v}")
        if llm_kwargs:
            ak.append("llm_kwargs=" + json.dumps(llm_kwargs))
        if model.get("api_base"):   # a model served here and tunnelled to the VM (sonnet55-sub, evals/claude_shim.py)
            ak.append(f"api_base={model['api_base']}")
        steps = (self.bench.get("budget") or {}).get("max_steps")
        if steps:
            ak.append(f"max_turns={steps}")
        if model.get("agent") == "claude-code":
            # Claude Code itself as the agent (Harbor's claude-code, in the task container, on a subscription's OAuth
            # token): the benchmark's step cap as its --max-turns, the Claude Code version the spec pins
            cc = model.get("claude_code") or {}
            ak = [f"max_turns={steps}"] if steps else []
            if cc.get("version"):
                ak.append(f"version={cc['version']}")
            return {"agent": "claude-code", "model": model["llm"], "agent_kwargs": ak,
                    "preinstall_tmux": bool(self.h.get("preinstall_tmux", True)), "claude_code": True}
        return {"agent": self.h.get("agent", "terminus-2"), "model": model["llm"], "agent_kwargs": ak,
                "preinstall_tmux": bool(self.h.get("preinstall_tmux", True))}

    def judge_after(self):
        """Grading after the run, on the laptop, with the Codex judge (`judge: {via: codex}`): the in-run verifier's judge
        call points at a closed port, so it calls no model, and a trial without a verdict is pending, not failed."""
        return (self.bench.get("judge") or {}).get("via") == "codex"

    def via_openrouter(self):
        """Every model call goes through OpenRouter, the judge's too: check_prediction.py picks openai/gpt-5.4 there,
        and runs with `store` off (OpenRouter refuses OpenAI's store: true, which only asks OpenAI to keep a copy)."""
        if self.judge_after():
            return False
        endpoint = (self.bench.get("judge") or {}).get("endpoint", "openrouter")
        if endpoint != "openrouter":
            raise SystemExit(f"{self.bench['name']}: the judge goes through OpenRouter only, not {endpoint!r}")
        return True

    def judge_env(self):
        if not self.via_openrouter():
            return f"export OPENAI_API_KEY=judged-after OPENAI_BASE_URL={DEAD}"
        return f"export OPENAI_API_KEY=$OPENROUTER_API_KEY OPENAI_BASE_URL={OPENROUTER}"

    # --- runner hooks

    def preflight(self, arms, model, customer):
        self.via_openrouter()
        if model.get("shim_on_vm"):   # haiku55-sub-orca: its shim runs on this VM, started here
            if not on_vm():
                raise SystemExit(f"model {model['name']} runs its shim on each VM of a run split across VMs "
                                 "(python -m evals run ... --on vm)")
        elif model.get("via") == "claude-shim":   # sonnet55-sub: the laptop's evals/claude_shim.py, through the tunnel
            pass
        elif model.get("agent") == "claude-code":   # sonnet55-cc-orca: Claude Code in each task container
            if not on_vm():
                raise SystemExit(f"model {model['name']} runs Claude Code on the token evals.remote ships to each VM "
                                 "(python -m evals run ... --on vm)")
            tf = f"{VM_REPO}/{CLAUDE_TOKEN_REL}"
            if not (os.path.isfile(tf) and open(tf).read().strip()):
                raise SystemExit(f"no Claude Code OAuth token in {tf} on {self.vm['name']} (evals.remote ships it)")
        elif not model["llm"].startswith("openrouter/"):
            raise SystemExit(f"model {model['name']}: every model call goes through OpenRouter (an openrouter/ model)")
        for a in arms:
            kind = (a.get("build") or {}).get("kind")
            if kind not in (None, "files"):
                if not on_vm():
                    raise SystemExit(f"arm {a['name']}: not run on ORCA-bench here: {NOT_ON_THE_VM}")
                if not self.served(a):
                    raise SystemExit(f"arm {a['name']}: a {kind} build isn't served on the VMs")
        if self.dry_run:
            # A dry run stops after the checks above, which read only the specs: it touches no host. No ssh, no sudo,
            # no cleanup of leftover jobs, no shutdown backstop, no shim, servers or key shipped.
            return {"dry_run": "specs checked; no host touched", "vm": self.vm, **self.settings(model)}
        if model.get("shim_on_vm"):
            self._shim = self.start_shim(model)
            shim_reachable(model)
            self._shim["first_call"] = shim_answers(model)
        elif model.get("via") == "claude-shim" and on_vm():
            shim_reachable(model)
        status, machine = self.state()
        if status != "RUNNING":
            v = self.vm
            raise SystemExit(f"the bench VM {v['name']} is {status}; start it with `gcloud compute instances start "
                             f"{v['name']} --project {v['project']} --zone {v['zone']}`, and stop it when the session is done")
        if on_vm():
            # A shard started again (its VM preempted, its run cut off) finds the jobs its last start launched: their
            # Harbor runs carry on detached, and a rebooted VM's Docker brings their stacks back. This start runs
            # those tasks again, so they go, with their stacks (teardown_sh) and the networks left with no container.
            jobs = f"evals-{os.path.basename(self.session_dir)}-"
            self.ssh("sudo bash -s", data="\n".join([
                f"pkill -f -- {shlex.quote('[-]-job-name ' + jobs)}; pkill -f -- {shlex.quote('[l]ogs/' + jobs)}",
                "sleep 5", teardown_sh(f"{self.evals}/tasks/{jobs}"),
                "docker network prune -f --filter label=com.docker.compose.project >/dev/null 2>&1", "true\n"]).encode(),
                timeout=1800)
        # A recorded job may have scheduled a shutdown; replace it with a backstop well past this session.
        self.ssh(f"sudo shutdown -c 2>/dev/null; sudo shutdown -h +{BACKSTOP_MIN} 'evals backstop' 2>/dev/null; true")
        self.put(f"{self.evals}/make_arm_tasks.py", open(MAKE_TASKS, "rb").read())
        self.put(f"{self.evals}/rejudge_errors.py", open(REJUDGE, "rb").read())
        for a in arms:
            self.memory(a)
            cmd = self.command(a)
            if cmd:
                self.put(cmd[1], self.section(a))
            elif self.served(a):
                self.put(self.section_path(a), self.section(a))
        # The run's one key, OPENROUTER_API_KEY: shipped over ssh (evals.remote does it for a VM's shard).
        if not on_vm():
            self.ship_key()
        # Its credit, before anything runs: refuse a run the key can't pay for. The key never goes on a command line.
        # A Claude Code subscription agent (`via: claude-shim`) calls no OpenRouter model here unless a served arm does:
        # OpenViking embeds its queries through OpenRouter; a memstore store that embeds locally, or a Mem0 Platform
        # one (its searches go to mem0), calls nothing.
        if model.get("via") == "claude-shim" and not any(self.calls_openrouter(a) for a in arms):
            return self.prepared(model, machine, self.serve(arms))
        kf = self.key_file()
        got = self.ssh("sudo bash -s", data="\n".join([
            "set -euo pipefail", f"K={keys.read_sh(kf)}",
            f'[ -n "$K" ] || {{ echo "no OPENROUTER_API_KEY in {kf}" >&2; exit 1; }}',
            "printf 'Authorization: Bearer %s\\n' \"$K\" | curl -s -H @- https://openrouter.ai/api/v1/key", ""]).encode())
        try:
            credit = json.loads(got or b"{}")
        except ValueError:
            raise SystemExit("couldn't read the OpenRouter key's credit from the VM")
        if credit.get("error"):
            raise SystemExit(f"OpenRouter refused the key in {kf}: {(credit['error'] or {}).get('message')}")
        left = (credit.get("data") or {}).get("limit_remaining")
        if left is not None and float(left) < 5:
            raise SystemExit(f"the run's OpenRouter key has ${float(left):.2f} left; top it up before a run")
        return self.prepared(model, machine, self.serve(arms))

    def prepared(self, model, machine, served):
        """The session's record of the bench it ran on, once the VM is ready."""
        orca = self.ssh(f"git -C {self.root}/ORCA-bench rev-parse HEAD").decode().strip()
        # as root, as the trials run it: the venv's Python may sit in a home folder the ssh user can't read
        harbor = self.ssh(f"sudo {self.root}/ORCA-bench/.venv/bin/harbor --version").decode().strip().splitlines()[-1]
        tasks = self.ssh(f"ls {self.h['tasks']} | wc -l").decode().strip()
        return {"vm": {**self.vm, "machine_type": machine}, "orca_bench": orca, "harbor": harbor,
                "tasks": {"path": self.h["tasks"], "count": int(tasks)}, "snapshot": self.h["snapshot"],
                "make_arm_tasks_sha256": _sha(MAKE_TASKS), "rejudge_sha256": _sha(REJUDGE),
                **self.settings(model), "judge": self.bench.get("judge"), **({"served": served} if served else {}),
                **({"shim": self._shim} if self._shim else {})}

    # --- a model's shim on this VM (`shim_on_vm`)

    def start_shim(self, model):
        """The model's evals/claude_shim.py on this VM, unless it is up already: Claude Code at the version the spec
        pins, installed once in CLAUDE_HOME, and the subscription's OAuth token, read from the file evals.remote
        shipped, in the shim's environment alone (never on a command line, in a log or in the shard's environment). It
        serves at least the run's trials at once and two more (`workers`), and logs each call to the session folder."""
        import signal
        import sys
        from evals import remote
        sv = model["shim_on_vm"]
        port, version = int(sv["port"]), str(sv["claude_code"])
        workers = max(int(sv.get("workers") or 0), int(getattr(self, "workers", 0) or 0) + 2)
        log = os.path.join(self.session_dir, "transport", f"claude-shim-{self.vm['name']}.jsonl")
        url, pid_file = f"http://127.0.0.1:{port}/", f"/opt/evals/claude-shim-{port}.pid"
        if self._up(url):
            return {"port": port, "claude_code": version, "log": R.rel(log), "started": False}
        self._sh(install_claude_sh(version), timeout=900)
        tf = f"{VM_REPO}/{remote.CLAUDE_TOKEN}"
        token = open(tf).read().strip() if os.path.isfile(tf) else ""
        if not token:
            raise SystemExit(f"no Claude Code OAuth token in {tf} on {self.vm['name']} (evals.remote ships it over "
                             "ssh)")
        os.makedirs(os.path.dirname(log), exist_ok=True)
        env = {"PATH": f"{CLAUDE_HOME}/.local/bin:/usr/local/bin:/usr/bin:/bin", "HOME": CLAUDE_HOME,
               "LANG": "C.UTF-8", "CLAUDE_BIN": f"{CLAUDE_HOME}/.local/bin/claude",
               "DISABLE_AUTOUPDATER": "1",   # the version stays the one installed, for the whole run
               "CLAUDE_CODE_OAUTH_TOKEN": token}
        with open(f"/opt/evals/claude-shim-{port}.out", "ab") as out:
            p = subprocess.Popen([sys.executable, "-m", "evals.claude_shim", "--port", str(port), "--workers",
                                  str(workers), "--log", log], cwd=R.ROOT, env=env, stdin=subprocess.DEVNULL,
                                 stdout=out, stderr=subprocess.STDOUT, start_new_session=True)
        with open(pid_file, "w") as f:
            f.write(str(p.pid))
        try:
            self._wait(url, f"the claude shim on :{port}", 120)
        except SystemExit:
            os.killpg(p.pid, signal.SIGTERM)
            raise
        return {"port": port, "workers": workers, "claude_code": version, "log": R.rel(log), "started": True}

    def close(self):
        """The shard's end (the runner calls it): the shim this VM started for the run (`start_shim`) is stopped; its
        log stays in the session folder, which goes back with the shard's results."""
        import signal
        if not (self._shim and on_vm()):
            return
        pid_file = f"/opt/evals/claude-shim-{self._shim['port']}.pid"
        try:
            pid = int(open(pid_file).read().strip())
            os.killpg(pid, signal.SIGTERM)
            os.unlink(pid_file)
        except (OSError, ValueError):
            pass

    def describe(self, task, arm, model, customer, run):
        s = self.settings(model)
        sv = self.served(arm)
        mem = (f"{sv['kind']} build {sv['manifest']['id']} behind {sv['gateway']}" if sv else
               (arm.get("build") or {}).get("path") or "no memory")
        return (f"{task} · {arm['name']}: Harbor {s['agent']} on {self.vm['name']} with {s['model']} "
                f"({', '.join(s['agent_kwargs'])}), {mem}")

    def run_task(self, task, arm, model, customer, run):
        s = self.settings(model)
        session = os.path.basename(self.session_dir)
        job = re.sub(r"[^A-Za-z0-9_.-]+", "-", f"evals-{session}-{task}-{arm['name']}-r{run}-{int(time.time())}")
        tasks_dir = f"{self.evals}/tasks/{job}"
        mem = self.memory(arm)
        cmd = self.command(arm)
        if cmd and not os.path.exists(os.path.join(specs.path(self.files(arm)["path"]), f"{task}.md")):
            raise SystemExit(f"arm {arm['name']}: its files have no {task}.md for {cmd[0]} to print")
        sv = self.served(arm)
        gw = None
        if sv:
            gw = {"bin": specs.path(sv["bin"]), "host": sv["host"],
                  "section": cmd[1] if cmd else self.section_path(arm)}
        mem_section = None
        by = self.memory_by_task(arm)
        if by:
            # A memory per task (claude-memory: each fold's folder): the task's folder goes to /app/memory and its
            # section.md in place of the pointer.
            if task not in by:
                raise SystemExit(f"arm {arm['name']}: {arm['serve']['by_task']} names no folder for {task}")
            mem = f"{mem}/{by[task]}/memory"
            mem_section = None if self.claude_memory(arm) else f"{mem.rsplit('/', 1)[0]}/section.md"
        launch = self.launcher(job, tasks_dir, task, arm["name"], mem, s, cmd, gw, mem_section,
                               claude_memory=self.claude_memory(arm))
        self.pace()
        t0 = time.time()
        self.ssh("sudo bash -s", data=launch.encode())
        while True:
            time.sleep(POLL_S)
            done = self.ssh(f"sudo test -f {self.root}/jobs/{job}/RUN_DONE && echo done || echo running").decode().strip()
            if done == "done":
                break
            if time.time() - t0 > TIMEOUT_S:
                # stopped, not left running beside its retry (the bracket keeps pkill off its own shell)
                self.ssh("sudo bash -s", data=(f"pkill -f -- {shlex.quote('[-]-job-name ' + job + ' ')}; sleep 5\n"
                         f"{teardown_sh(tasks_dir + '/')}\nrm -rf {tasks_dir} {tasks_dir}.bin\n").encode(),
                         timeout=900, check=False)
                raise InfraError(f"job {job} still running after {TIMEOUT_S} s")
        # Judge again from the saved report where the in-container judge call failed (graded after the run, it waits).
        if self.via_openrouter():
            self.ssh("sudo bash -s", data=(f"{self.key_env()}\n{self.judge_env()}\n"
                     f"{self.root}/ORCA-bench/.venv/bin/python {self.evals}/rejudge_errors.py --base-url {OPENROUTER} "
                     f"{self.root}/jobs/{job} --tasks-dir {tasks_dir} --python {self.root}/ORCA-bench/.venv/bin/python "
                     f">/dev/null 2>&1; true\n").encode(), timeout=1200, check=False)
        trial = self.fetch(job, arm["name"], run)
        # The arm's task package holds the answers; it stays on the VM only as long as the trial needs it.
        self.ssh(f"sudo rm -rf {tasks_dir} {tasks_dir}.bin", check=False)
        return self.read(trial, task, s, job)

    # --- steps

    def pace(self):
        """Start trials at most one every LAUNCH_GAP_S on this VM: each brings up the system's ~28 containers, and
        many starting at once (a fresh VM's first wave, a retry wave) is when terminus-2 fails to start tmux."""
        with self._pace:
            wait = self._last_launch + LAUNCH_GAP_S - time.time()
            if wait > 0:
                time.sleep(wait)
            self._last_launch = time.time()

    def section_path(self, arm):
        """Where a served arm's section goes on the VM."""
        return f"{self.evals}/sections/{arm['name']}-{hashlib.sha256(self.section(arm)).hexdigest()[:12]}.md"

    def launcher(self, job, tasks_dir, task, arm, mem, s, cmd=None, gw=None, mem_section=None, claude_memory=False):
        """A root shell script that makes the arm's task package and starts the Harbor job in the background. `gw`
        (a served arm): its gateway's tools (`bin`, a folder), its `section` on the VM and the `host` its tools reach.
        `mem_section` (a memory per task): the task's section on the VM, in place of the memory folder's pointer.
        With Claude Code as the agent (`s["claude_code"]`), auto memory is off in every arm (managed settings in the
        image) but a `claude_memory` arm's, whose folder is copied to CLAUDE_MEMORY and seeded into Claude Code's own
        memory (Harbor's memory_dir); the subscription's token, shipped by evals.remote, is in the job's environment."""
        self.via_openrouter()
        q = shlex.quote
        make = [f"{self.root}/ORCA-bench/.venv/bin/python", f"{self.evals}/make_arm_tasks.py", "--tasks-dir", self.h["tasks"],
                "--ids", f"{tasks_dir}.ids", "--arm", arm, "--out", tasks_dir]
        command = []
        if gw:
            # The gateway's tools, and the arm's per-task command beside them, in one folder for the image.
            command = [f"mkdir -p {tasks_dir}.bin", f"cp {q(gw['bin'])}/* {tasks_dir}.bin/"]
        if cmd:
            # The task's own file, printed by the command: a shell script holding it between two fence lines.
            name, section = cmd
            fence = f"END_OF_{name.upper()}_{os.urandom(6).hex()}"
            script = f"{tasks_dir}.bin/{name}"
            command += [f"mkdir -p {tasks_dir}.bin",
                        f"if grep -qx {q(fence)} {q(f'{mem}/{task}.md')}; then echo 'fence in the file' >&2; exit 1; fi",
                        f"printf '#!/bin/sh\\ncat <<'\\''%s'\\''\\n' {q(fence)} > {script}",
                        f"cat {q(f'{mem}/{task}.md')} >> {script}",
                        f"printf '%s\\n' {q(fence)} >> {script}"]
        if gw:
            make += ["--insert", gw["section"], "--bin", f"{tasks_dir}.bin", "--extra-host", gw["host"]]
        elif cmd:
            make += ["--insert", cmd[1], "--bin", f"{tasks_dir}.bin"]
        elif mem:
            make += ["--memory", mem] + (["--insert", mem_section] if mem_section else [])
        cc = s.get("claude_code")
        if cc:
            if claude_memory:
                if not mem:
                    raise SystemExit(f"arm {arm}: a claude_memory arm needs its memory folder")
                make += ["--memory-target", CLAUDE_MEMORY]
            make += ["--claude-settings", json.dumps({"autoMemoryEnabled": bool(claude_memory)})]
        if s["preinstall_tmux"]:
            make.append("--preinstall-tmux")
        harbor = [f"{self.root}/ORCA-bench/.venv/bin/harbor", "run", "-y", "-q", "--mounts-json", "$MOUNTS", "-p", tasks_dir,
                  "-a", s["agent"], "-m", s["model"]]
        for k in s["agent_kwargs"]:
            harbor += ["--ak", k]
        if cc and claude_memory:
            harbor += ["--ak", f"memory_dir={CLAUDE_MEMORY}"]
        cache = f"/root/.cache/sre-snapshot-cache/{self.h['snapshot']}"
        run = "\n".join([
            "set -uo pipefail",
            # OPENROUTER_API_KEY from the pool's secret file, and no other key (never the image's .env.full)
            self.key_env(),
            *([f"export CLAUDE_FORCE_OAUTH=1 CLAUDE_CODE_OAUTH_TOKEN=\"$(cat {q(VM_REPO + '/' + CLAUDE_TOKEN_REL)})\"",
               '[ -n "$CLAUDE_CODE_OAUTH_TOKEN" ] || { echo "no Claude Code token" >&2; exit 1; }'] if cc else []),
            "export LITELLM_MODE=PRODUCTION",
            # The VM's MTU is 1460 and Docker's 1500: clamp, or container HTTPS breaks now and then.
            "iptables -t mangle -C FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --clamp-mss-to-pmtu 2>/dev/null "
            "|| iptables -t mangle -A FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --clamp-mss-to-pmtu",
            f"export SNAPSHOT_CACHE_HOST_DIR={q(cache)}",
            f"MOUNTS='[{{\"type\":\"bind\",\"source\":\"{cache}\",\"target\":\"{cache}\",\"read_only\":true}}]'",
            f"cd {self.root}/ORCA-bench",
            " ".join(q(x) if x != "$MOUNTS" else '"$MOUNTS"' for x in harbor)
            + (f' --ve OPENAI_API_KEY="$OPENROUTER_API_KEY" --ve OPENAI_BASE_URL={OPENROUTER}' if self.via_openrouter()
               else f' --ve OPENAI_API_KEY=judged-after --ve OPENAI_BASE_URL={DEAD}')
            + f" -o {self.root}/jobs --job-name {q(job)} -n 1",
            'echo "harbor exited $?"',
            # its stack goes, however Harbor ended (a setup that failed partway leaves it up): teardown_sh
            teardown_sh(f"{tasks_dir}/"),
            f"mkdir -p {self.root}/jobs/{job} && touch {self.root}/jobs/{job}/RUN_DONE",
        ])
        return "\n".join([
            "set -euo pipefail",
            f"mkdir -p {self.evals}/tasks {self.evals}/logs",
            f"test ! -e {self.root}/jobs/{job}",
            # the run's key is there (shipped over ssh), or the job never starts
            f"grep -Eq '^[[:space:]]*(export[[:space:]]+)?{keys.ONLY}[[:space:]]*=' {q(self.key_file())}",
            f"echo {q(task)} > {tasks_dir}.ids",
            *command,
            " ".join(q(x) for x in make),
            # the judge goes through OpenRouter, which refuses store: true (it only asks OpenAI to keep a copy)
            f"sed -i 's/\"store\": True,/\"store\": False,/' {tasks_dir}/*/tests/check_prediction.py",
            f"! grep -q '\"store\": True,' {tasks_dir}/*/tests/check_prediction.py",
            f"cat > {self.evals}/logs/{job}.sh <<'RUN'\n{run}\nRUN",
            f"setsid nohup bash {self.evals}/logs/{job}.sh > {self.evals}/logs/{job}.log 2>&1 < /dev/null &",
        ]) + "\n"

    def fetch(self, job, arm, run):
        """Copy the job's trial back into the session folder; returns its local path."""
        trials = self.ssh(f"sudo bash -c 'cd {self.root}/jobs/{job} && ls -d *__* 2>/dev/null || true'").decode().split()
        if len(trials) != 1:
            log = self.ssh(f"sudo tail -5 {self.evals}/logs/{job}.log 2>/dev/null || true").decode().strip()
            raise InfraError(f"job {job} made {len(trials)} trials: {log[-300:]}")
        t = trials[0]
        keep = " ".join(shlex.quote(f"{t}/{k}") for k in KEEP)
        data = self.ssh(f"sudo bash -c 'cd {self.root}/jobs/{job} && tar czf - --ignore-failed-read {keep} 2>/dev/null || true'",
                        data=b"", timeout=600)
        dst = os.path.join(self.session_dir, "trials", arm, f"run{run}")
        os.makedirs(dst, exist_ok=True)
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tf:
            for m in tf.getmembers():
                if m.name.startswith("/") or ".." in m.name.split("/") or not (m.isfile() or m.isdir()):
                    raise InfraError(f"job {job}: unexpected file {m.name} in the trial")
            tf.extractall(dst)
        for name in ("config.json", "result.json"):
            redact(os.path.join(dst, t, name))
        redact_token(os.path.join(dst, t))
        return os.path.join(dst, t)

    def read(self, trial, task, s, job):
        """The row's fields, read from a trial folder as the importer reads a recorded one."""
        t = importer._trial(trial)
        failure = trial_failure(trial)
        if failure:   # the agent never ran, or its model calls failed: infrastructure, so retried
            raise InfraError(f"{task}: {failure['why']}", kind=failure["kind"], retry_after=failure["retry_after"])
        pending = t["why"] == "no verdict" and self.judge_after()   # graded after the run: not a failure
        if t["why"] and not pending:
            raise InfraError(f"{task}: {t['why']}" + (f" ({t['exception']})" if t["exception"] else ""))
        if pending:
            t = dict(t, why=None, rew=None)
        meta = importer._load(importer.META) or {}
        r = importer._row(t, "evals", meta, set(), 0) if not pending else importer._row(dict(t, why="graded later"),
                                                                                         "evals", meta, set(), 0)
        return {"attrs": {k: v for k, v in r["attrs"].items() if k != "subset293"}, "metrics": r["metrics"],
                "grader": r["grader"] if not pending else {"pending": f"codex:{self.bench['judge']['model']}"},
                "cost_usd": r["cost_usd"], "tokens_in": r["tokens_in"],
                "tokens_out": r["tokens_out"], "steps": r["steps"], "latency_s": r["latency_s"],
                "error": t["exception"], "trace": r["trace"],
                "setup": {**r["setup"], "model": s["model"], "preinstall_tmux": s["preinstall_tmux"], "job": job,
                          "judge_endpoint": OPENROUTER if self.via_openrouter() else f"codex:{self.bench['judge']['model']}",
                          "judge_cost_usd": judge_cost(trial, (self.bench.get("judge") or {}).get("price"))}}

    def failed_fields(self, trial, task, s, job, attempts=1):
        """A failed row's fields (evals/infra.py) for a trial that ended for infrastructure: no metrics, whatever a judge
        made of its report kept aside (`grader.discarded`), and what it cost."""
        t = importer._trial(trial)
        failure = trial_failure(trial) or {"kind": "no_verdict", "why": t["why"] or "no verdict", "retry_after": None}
        meta = importer._load(importer.META) or {}
        r = importer._row(dict(t, why="infra failure"), "evals", meta, set(), 0)
        graded = importer._row(t, "evals", meta, set(), 0) if not t["why"] else None
        return {"attrs": {k: v for k, v in r["attrs"].items() if k != "subset293"}, "metrics": r["metrics"],
                "grader": infra.verdict(failure["kind"], attempts, failure["retry_after"],
                                        **({"discarded": {"metrics": graded["metrics"], "grader": graded["grader"]}}
                                           if graded else {})),
                "cost_usd": r["cost_usd"], "tokens_in": r["tokens_in"], "tokens_out": r["tokens_out"],
                "steps": r["steps"], "latency_s": r["latency_s"],
                "error": infra.describe(failure["kind"], attempts, f"{task}: {failure['why']}"), "trace": r["trace"],
                "setup": {**r["setup"], "model": s["model"], "preinstall_tmux": s["preinstall_tmux"], "job": job,
                          "judge_endpoint": OPENROUTER if self.via_openrouter() else f"codex:{self.bench['judge']['model']}",
                          "judge_cost_usd": judge_cost(trial, (self.bench.get("judge") or {}).get("price"))}}



def teardown_sh(prefix):
    """Shell that removes the Docker Compose stacks Harbor brought up from task folders under `prefix` (one job's, or
    every job's of a session), found by the project directory Compose records on each container: their containers,
    networks and volumes. Harbor leaves a stack up when its setup fails partway or its job is cut off; on 2026-11-03
    one VM had 667 such containers, whose DNS lookups (~28 a second) broke name resolution on the VM, so every later
    trial failed at its image pull and the shard's results couldn't be uploaded."""
    fmt = '{{.Label "com.docker.compose.project"}} {{.Label "com.docker.compose.project.working_dir"}}'
    return "\n".join([
        f"P=$(docker ps -a --format {shlex.quote(fmt)} | awk -v d={shlex.quote(prefix)} 'index($2, d) == 1 {{print $1}}' "
        "| sort -u)",
        "for p in $P; do",
        '  docker ps -aq --filter "label=com.docker.compose.project=$p" | xargs -r docker rm -f -v >/dev/null 2>&1',
        '  docker network ls -q --filter "label=com.docker.compose.project=$p" | xargs -r docker network rm >/dev/null 2>&1',
        '  docker volume ls -q --filter "label=com.docker.compose.project=$p" | xargs -r docker volume rm >/dev/null 2>&1',
        "done",
        "true",
    ])


def setup_failed(trial):
    """A trial whose setup raised before the agent took a step (terminus-2's "Failed to start tmux session", a Docker
    build): it says nothing about the arm."""
    res = importer._load(os.path.join(trial, "result.json")) or {}
    traj = importer._load(os.path.join(trial, "agent", "trajectory.json")) or {}
    return bool(res.get("exception_info")) and not traj.get("steps")


def trial_failure(trial):
    """{kind, why, retry_after} for a trial that ended for infrastructure, else None:
    - its setup failed before the agent's first step (`setup`);
    - its harness raised anything but an agent's own outcome (out of time or context): a model-API error terminus-2
      gave up on (OpenRouter's 402 `credits`, 429 `rate_limit`, a DNS or connection failure `connection`, ...) or a
      crash (`harness`), at any step. The report it leaves is empty or partial."""
    res = importer._load(os.path.join(trial, "result.json")) or {}
    ei = res.get("exception_info") or {}
    if not ei:
        return None
    exc, msg = ei.get("exception_type"), ei.get("exception_message") or ""
    if setup_failed(trial):
        return {"kind": "setup", "why": f"the trial's setup failed ({exc}); the agent never ran", "retry_after": None}
    kind = infra.agent_failed(exc, msg)
    if not kind:
        return None
    steps = len((importer._load(os.path.join(trial, "agent", "trajectory.json")) or {}).get("steps") or [])
    return {"kind": kind, "retry_after": infra.retry_after(msg),
            "why": f"the agent's run ended on {exc} after {steps} step{'s' * (steps != 1)}: {msg.strip()[:300]}"}


def finished_trials(sdir):
    """{(task, arm, run): [trial, ...]}: every trial of the session that finished, earliest first."""
    import collections
    by = collections.defaultdict(list)
    for t in glob.glob(os.path.join(sdir, "trials", "*", "run*", "*__*")):
        res = {}
        try:
            res = json.load(open(os.path.join(t, "result.json")))
        except (OSError, ValueError):
            pass
        if not res.get("finished_at"):
            continue
        parts = t.split(os.sep)
        by[(os.path.basename(t).split("-", 1)[0], parts[-3], int(parts[-2][3:]))].append((res.get("started_at") or "", t))
    return {k: [t for _, t in sorted(v)] for k, v in by.items()}


def first_trials(sdir):
    """{(task, arm, run): trial}: each task × arm × run's first trial the agent finished. Which trial is picked never
    depends on how it was graded; a trial that ended for infrastructure (trial_failure: its setup failed, or its model
    calls did) isn't one the agent finished."""
    out = {}
    for k, ts in finished_trials(sdir).items():
        ok = [t for t in ts if not trial_failure(t)]
        if ok:
            out[k] = ok[0]
    return out


def judge_session(bench, session, workers=32, model=None, redo=False, out=print):
    """Grade a session's trials on this machine with the Codex judge (orca-bench/scripts/judge_codex.py): each task ×
    arm × run's first finished trial, many at once; then write each arm's rows from them (reread). The trials are the
    session's own folder: a run split across VMs brings them back when it collects."""
    from evals import results as R2, session as SS2
    j = bench.get("judge") or {}
    model = model or j["model"]
    sdir = SS2.session_dir(bench["name"], session)
    picks = first_trials(sdir)
    if not picks:
        raise SystemExit(f"no finished trials in {R2.rel(sdir)}")
    tasks_dir, python = specs.path(j["tasks_dir"]), specs.path(j["python"])
    cmd = [python, JUDGE, *sorted(picks.values()), "--tasks-dir", tasks_dir, "--model", model, "--python", python,
           "-j", str(workers)] + (["--redo"] if redo else [])
    out(f"grading {len(picks)} trials with codex:{model}, {workers} at a time")
    from evals.adapters import openrouter_only
    r = subprocess.run(cmd, capture_output=True, text=True, env=openrouter_only(os.environ))
    out("\n".join((r.stdout or r.stderr).strip().splitlines()[-4:]))
    return reread(bench, session, out)


def reread(bench, session, out=print):
    """Write each arm's rows from the session's trials, as `judge` does once it has graded them, calling no judge:
    each task × arm × run's first trial the agent finished (first_trials), with the trials it replaced as its retries;
    and a failed row (evals/infra.py) for one whose every trial ended for infrastructure (trial_failure), so a trial
    the agent's model calls cut short is never graded as a wrong answer."""
    import collections
    from evals import results as R2, runner as runner_, session as SS2
    sdir = SS2.session_dir(bench["name"], session)
    trials = finished_trials(sdir)
    picks = first_trials(sdir)
    manifests = SS2.manifests(bench["name"], session)
    if not manifests:
        raise SystemExit(f"no manifest in {R2.rel(sdir)}")
    owner = {}   # task -> the manifest of the shard (or run) that ran it
    for mpath, m in manifests:
        tasks = specs.tasks(bench, m["split"])
        sh = m.get("shard")
        for task in (runner_.shard_of(bench, tasks, (sh["i"], sh["k"])) if sh else tasks):
            owner.setdefault(task, (mpath, m))
    adapter = Orca(bench, sdir)
    rows = collections.defaultdict(dict)
    for (task, arm, run), ts in sorted(trials.items()):
        mpath, m = owner.get(task) or manifests[0]
        s = adapter.settings(m["model"])
        trial = picks.get((task, arm, run))
        try:
            if not trial:
                raise InfraError("no trial the agent finished")
            fields = adapter.read(trial, task, s, os.path.basename(trial))
        except InfraError:
            trial = trial or ts[-1]
            fields = adapter.failed_fields(trial, task, s, os.path.basename(trial), attempts=len(ts))
        rows[arm][(task, run)] = R2.row(
            benchmark=bench["name"], split=m["split"], task=task, unit=runner_._unit(bench, task), arm=arm,
            build=(m["builds"].get(arm) or {}).get("id"), model=m["model"]["llm"], run=run, session=session, **fields,
            retries=len(ts) - 1,
            source={"runner": "python -m evals run; graded by python -m evals judge", "manifest": os.path.basename(mpath)})
    for arm, got in rows.items():
        keep = [{k: v for k, v in r.items() if k != "_group"} for r in R2.load(bench["name"], session, arm)
                if (r["task"], r["run"]) not in got]
        R2.write(keep + list(got.values()), bench["name"], session, arm)
        n = sum(1 for r in got.values() if not infra.failed(r))
        bad = sum(1 for r in got.values() if (r.get("grader") or {}).get("verdict") == "infra failure")
        out(f"  {arm}: {n} of {len(got)} graded" + (f", {bad} failed for infrastructure (not graded)" if bad else ""))
    return rows
