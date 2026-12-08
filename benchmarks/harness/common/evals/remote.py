"""Runs split across spot VMs, when `python -m evals run` says --on vm (the published runs sent their mini and full runs
here; in this public harness a run stays local unless it asks). evals/vms.yaml names the cloud project, network,
bucket and service account through environment variables: fill them in for your own Google Cloud project.

The laptop only orchestrates; the work runs on the VMs, and the laptop can sleep while it does.
1. **Make the VMs.** K spot VMs from the benchmark's pool (evals/vms.yaml), labelled with the session. K is the
   benchmark's `remote` count for the run's size, and never more than its units.
2. **Ship.** The repo files the pool lists, as they are in this working tree, with the checkout's commit and local
   changes pinned in .evals-git-pin.json (evals.session.git_pin reads it), and the pool's bundles (a harness checkout)
   go through the bucket; the pool's secrets go over ssh: files holding OPENROUTER_API_KEY alone, the only key a run
   needs (evals.keys refuses a file with any other). The pool's setup script installs the rest.
   A served arm's build goes too: every VM gets its own copy and serves it itself (`stores`). An OpenViking build's
   archive is unpacked under /opt/evals/stores/; a memstore `serve --local` store at the absolute path it was made
   at, with memstore's Linux binary and embedding model (evals/memstore.lock's [linux] bundle) in /opt/evals/memstore.
   A Mem0 Platform build is hosted: the VM gets its documents (docs.jsonl.gz) under /opt/evals/stores/.
   Beyond OPENROUTER_API_KEY, a run ships only what an arm or the model names (`other_secrets`), over ssh like the
   pool's secrets: the Mem0 Platform key for a mem0-platform arm's gateway, and a Claude Code subscription's OAuth
   token for a model whose shim runs on each VM (`shim_on_vm`).
   Each is checked against its sha256 on the VM. They go through the bucket once per content (stores/<sha256>.tgz),
   copied into the session's folder there for each run.
   A benchmark whose dataset isn't in the repo says `remote: {dataset: true}` (LongMemEval-S's 277 MB): the file,
   checked here against the sha256 its spec pins, goes the same way, gzipped (stores/<sha256>.gz), and each VM unpacks
   it into its copy of the repo and checks that sha256 again (`data`).
3. **Start.** VM i runs `python -m evals run ... --shard i/K --on local`, detached, with EVALS_ON_VM=1 and every
   key-like variable but OPENROUTER_API_KEY unset.
4. **Watch.** Rows are counted as they land. A preempted VM is started again, and its shard resumes where it stopped.
   A model served on this laptop (`tunnel: <port>` in evals/models.yaml: sonnet55-sub, evals/claude_shim.py) is
   reached from each VM through a reverse ssh tunnel to the laptop's 127.0.0.1:<port>, opened before the VM's shard
   starts and kept up while it runs; nothing of the laptop's (no credential, no Claude Code) goes to the VM. A model
   whose shim runs on each VM instead (`shim_on_vm`: haiku55-sub-orca, for runs on more VMs than one laptop's shim
   can serve) has no tunnel: the VM's shard starts its own shim with the token `other_secrets` shipped
   (evals/adapters/orca.py start_shim).
5. **Collect.** Each shard's session folder comes back through the bucket and is merged into
   results/<benchmark>/<session>/; the report prints (evals.report), and the VMs are deleted.
6. **Retry** (`python -m evals remote retry <benchmark> --session S`). A collected session's failed rows (an
   infrastructure failure after its retries, evals/infra.py) run again on fresh VMs, into the same session: each
   shard with a failed row gets a VM, cut as before (the same K, so the same tasks), and the session's rows go with
   the repo, so the shard's runner skips what scored (runner.scored) and runs only the failed (task, arm, run)s. A
   graded outcome never runs again. A shard that stopped without finishing (its VM restarted too often) leaves rows
   that never ran (never_ran): its shard gets a VM too, and its runner runs them. They come back as in 5 (a scored
   row replaces the failed one, runner._rewrite); each earlier round's VMs and VM-minutes stay in remote.json under
   `rounds`.

results/<benchmark>/<session>/remote.json records the VMs and where the run stands, so
`python -m evals remote watch <benchmark> --session S` picks a run up again after the laptop slept or the terminal
closed, and `python -m evals remote down` deletes its VMs.
"""
import datetime
import filecmp
import fnmatch
import hashlib
import io
import json
import os
import re
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor

import yaml

from evals import keys
from evals import report
from evals import results as R
from evals import runner
from evals import session as SS
from evals import specs

CONFIG = os.path.join(R.ROOT, "evals", "vms.yaml")
WORK = "/opt/evals"                 # on each VM: the repo at WORK/harness, the run's log and pid beside it
POLL_S = 60
SSH_READY_S = 600


class RemoteError(Exception):
    pass


def config():
    """evals/vms.yaml, with ${VAR} references filled from the environment (EVALS_GCP_PROJECT and the rest: the
    file's header), so the VM fan-out runs in the caller's own cloud project."""
    with open(CONFIG) as f:
        return yaml.safe_load(os.path.expandvars(f.read()))


def remote_spec(bench):
    r = bench.get("remote")
    if not r:
        return None
    pools = config()["pools"]
    if r["pool"] not in pools:
        raise specs.SpecError(f"{bench['name']}: no VM pool {r['pool']!r} in evals/vms.yaml")
    return r


def where(bench, size_label, on=None):
    """vm or local. Mini and full runs go to VMs when the benchmark has a pool; a custom run stays here unless asked."""
    if on:
        if on == "vm" and not bench.get("remote"):
            raise SystemExit(f"{bench['name']} has no VM pool yet (a `remote:` block in its spec); run it --on local")
        return on
    # Public harness: every run stays on this machine unless it asks for VMs (--on vm, with evals/vms.yaml filled in
    # for your own cloud project). The published runs used --on vm for mini and full sizes.
    return "local"


# --- gcloud

TRANSIENT = re.compile(r"gcloud crashed \(ConnectionError\)|Connection aborted|Read timed out|"
                       r"Connection reset|Remote end closed|503|Temporarily unavailable|"
                       r"exited with return code \[255\]|failed to connect to backend", re.I)


def _error(stderr):
    """gcloud's own error line, not the advice it prints after a crash."""
    lines = [x.strip() for x in stderr.decode(errors="replace").splitlines() if x.strip()]
    i = next((j for j, x in enumerate(lines) if x.startswith("ERROR")), None)
    if i is None:
        return (lines[-1] if lines else "no output")[-400:]
    # the error and the lines that say what it was ("Could not fetch resource:" names it on the next line)
    return " ".join(lines[i:i + 4])[-600:]


def _run(cmd, data=None, timeout=900, check=True, tries=4):
    """Run a command; a gcloud call that failed on the network is tried again, up to `tries` times."""
    for attempt in range(tries):
        try:
            r = subprocess.run(cmd, input=data, capture_output=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            if attempt + 1 < tries and cmd[0] == "gcloud":
                continue
            raise RemoteError(f"timed out after {timeout} s: {' '.join(cmd[:6])}")
        if r.returncode and cmd[0] == "gcloud" and TRANSIENT.search(r.stderr.decode(errors="replace")) \
                and attempt + 1 < tries:
            time.sleep(10 * (attempt + 1))
            continue
        break
    if check and r.returncode:
        raise RemoteError(f"{' '.join(cmd[:4])} exited {r.returncode}: {_error(r.stderr)}")
    return r


def ssh(vm, command, data=None, timeout=900, check=True, tries=4):
    """Run a command on a VM through IAP; returns its stdout as bytes. A dropped connection is tried again, so
    every command sent this way must be safe to run twice."""
    c = config()
    return _run(["gcloud", "compute", "ssh", f"{c['user']}@{vm['name']}", "--project", c["project"], "--zone",
                 vm["zone"], "--tunnel-through-iap", "--quiet", "--command", command],
                data=data, timeout=timeout, check=check, tries=tries).stdout


def vm_status(vm):
    c = config()
    r = _run(["gcloud", "compute", "instances", "describe", vm["name"], "--project", c["project"], "--zone", vm["zone"],
              "--format", "value(status)"], check=False)
    if r.returncode and TRANSIENT.search(r.stderr.decode(errors="replace")):
        return "UNREACHABLE"
    return r.stdout.decode().strip() or "MISSING"


def _label(s):
    return re.sub(r"[^a-z0-9-]", "-", s.lower())[:63].strip("-") or "x"


def names(benchmark, session, k, round_=0):
    """VM i of a run is evals-<benchmark>-<hash>-i; a retry round's VMs (`retry`) have a hash of their own."""
    h = hashlib.sha256(f"{benchmark}|{session}{f'|retry{round_}' if round_ else ''}".encode()).hexdigest()[:6]
    short = re.sub(r"[^a-z0-9]", "", benchmark.lower())[:8]
    return [f"evals-{short}-{h}-{i}" for i in range(1, k + 1)]


SPREAD = 8   # more VMs than this are spread over the zones: spot preemptions come a zone at a time
GONE = ("TERMINATED", "STOPPED", "STOPPING", "SUSPENDED", "SUSPENDING")


def create(benchmark, session, pool_name, k, out=print, shards=None, round_=0):
    """Make K spot VMs (or one for each of `shards`, of K); returns [{name, zone, shard}]. Up to SPREAD go in the first
    zone with capacity; more are dealt over the region's zones, each group in the first zone (from its own) with
    capacity."""
    c = config()
    vms = names(benchmark, session, k, round_)
    vms = [vms[i - 1] for i in shards] if shards else vms
    k = len(vms)
    zones = c["zones"]
    groups = min(len(zones), -(-k // SPREAD)) if k > SPREAD else 1
    parts = [(vms[g::groups], zones[g:] + zones[:g]) for g in range(groups)]
    def one(p):
        try:
            return _create_in(p[0], p[1], pool_name, benchmark, session, out)
        except RemoteError as e:
            return e
    with ThreadPoolExecutor(max_workers=groups) as pool_:   # the groups are made at once
        got = list(pool_.map(one, parts))
    made = [{"name": n, "zone": zone, "shard": int(n.rsplit("-", 1)[1])}
            for (part, _), zone in zip(parts, got) if not isinstance(zone, RemoteError) for n in part]
    failed = [e for e in got if isinstance(e, RemoteError)]
    if failed:   # all or none: the groups that were made go too
        if made:
            delete(made, out)
        raise failed[0]
    return sorted(made, key=lambda v: v["shard"])


def _create_in(vms, zones, pool_name, benchmark, session, out):
    """Make these spot VMs in the first of `zones` with capacity for all of them; returns the zone."""
    c, pool = config(), config()["pools"][pool_name]
    k = len(vms)
    base = ["gcloud", "compute", "instances", "create", *vms, "--project", c["project"],
            "--machine-type", pool["machine"], "--provisioning-model", "SPOT",
            "--instance-termination-action", "STOP", "--network", c["network"], "--subnet", c["subnet"],
            "--service-account", c["service_account"], "--scopes", "cloud-platform", "--boot-disk-size", f"{pool['disk_gb']}GB", "--boot-disk-type", "pd-balanced",
            "--labels", f"evals-benchmark={_label(benchmark)},evals-session={_label(session)}", "--quiet"]
    # evals-remote: the firewall rule allow-ssh-iap-evals-remote lets IAP's ssh in (and nothing else)
    base += ["--tags", ",".join(["evals-remote", *(pool.get("tags") or [])])]
    if pool.get("snapshot"):
        base += ["--source-snapshot", pool["snapshot"]]
    else:
        img = image_for(pool)
        base += ["--image-family", img["family"], "--image-project", img["project"]]
    last = None
    for zone in zones:
        r = _run(base + ["--zone", zone], timeout=900, check=False)
        made = [v for v in vms if vm_status({"name": v, "zone": zone}) not in ("MISSING", "")]
        if r.returncode == 0 or len(made) == k:   # a create the network cut off may still have made them all
            out(f"  made {k} spot {pool['machine']} VMs in {zone}: {', '.join(vms)}")
            return zone
        last = _error(r.stderr)
        # Whatever was made in a zone without capacity for all of them goes, so the next zone starts clean.
        _run(["gcloud", "compute", "instances", "delete", *vms, "--project", c["project"], "--zone", zone, "--quiet"],
             check=False)
        if not re.search(r"ZONE_RESOURCE_POOL_EXHAUSTED|STOCKOUT|does not have enough resources|QUOTA", last, re.I):
            break
    raise RemoteError(f"couldn't make the VMs: {last or 'unknown error'}")


def image_for(pool):
    """The pool's prebaked image family if it has been made (`python -m evals remote image <pool>`), else its base."""
    c = config()
    baked = pool.get("baked")
    if baked and _run(["gcloud", "compute", "images", "describe-from-family", baked, "--project", c["project"],
                       "--format", "value(name)"], check=False).returncode == 0:
        return {"family": baked, "project": c["project"]}
    return pool["image"]


def bake(pool_name, out=print):
    """Make the pool's image: a VM from its base image, set up with this checkout's bundles (system packages, the
    harness's Python and its dependencies cached), then an image in the pool's `baked` family from its disk. A run's
    setup on it only syncs the harness, in seconds."""
    c, pool = config(), config()["pools"][pool_name]
    if not pool.get("baked") or pool.get("snapshot"):
        raise SystemExit(f"pool {pool_name} has no image to bake (it needs `image` and `baked` in evals/vms.yaml)")
    session = f"bake-{SS.now()[:19].replace(':', '').replace('T', '-')}"
    bench = {"name": "bake", "harness": {"patches": []}}
    blobs = bundles(bench, [], pool)
    secrets(pool)   # the image holds none, but a bad file is refused here too
    ensure_bucket()
    gs = ship("bake", session, blobs)
    vm = create("bake", session, pool_name, 1, out)[0]
    try:
        prepare(vm, dict(pool, baked=None), gs, blobs, {})
        # what a run makes fresh goes; the system, uv's Python and its cache stay
        ssh(vm, f"sudo rm -rf {WORK}/harness {WORK}/in && sudo apt-get clean && sudo sync")
        _run(["gcloud", "compute", "instances", "stop", vm["name"], "--project", c["project"], "--zone", vm["zone"]],
             timeout=900)
        name = f"{pool['baked']}-{SS.now()[:10].replace('-', '')}-{hashlib.sha256(session.encode()).hexdigest()[:4]}"
        _run(["gcloud", "compute", "images", "create", name, "--project", c["project"], "--family", pool["baked"],
              "--source-disk", vm["name"], "--source-disk-zone", vm["zone"],
              "--labels", f"evals-pool={_label(pool_name)}"], timeout=1800)
        out(f"  made image {name} in family {pool['baked']}")
        return name
    finally:
        delete([vm], out)


def delete(vms, out=print):
    c = config()
    by = {}
    for v in vms:
        untunnel(v)
        by.setdefault(v["zone"], []).append(v["name"])
    for zone, ns in by.items():
        _run(["gcloud", "compute", "instances", "delete", *ns, "--project", c["project"], "--zone", zone, "--quiet"],
             timeout=900, check=False)
    out(f"  deleted {', '.join(v['name'] for v in vms)}")


def listing():
    c = config()
    r = _run(["gcloud", "compute", "instances", "list", "--project", c["project"], "--filter", "labels.evals-session:*",
              "--format", "value(name,zone.basename(),status,labels.evals-benchmark,labels.evals-session,creationTimestamp)"])
    return [dict(zip(("name", "zone", "status", "benchmark", "session", "created"), line.split("\t")))
            for line in r.stdout.decode().splitlines() if line.strip()]


# --- what goes to the VMs

def _ls(paths, root):
    """Files under `root` matching the pool's paths, as they are in the working tree (tracked or not, never ignored)."""
    r = _run(["git", "-C", root, "ls-files", "--cached", "--others", "--exclude-standard", "-z", "--", *paths])
    return sorted({f for f in r.stdout.decode().split("\0") if f and os.path.isfile(os.path.join(root, f))})


def _tar(root, files, extra=None):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        for f in files:
            tf.add(os.path.join(root, f), arcname=f, recursive=False)
        for name, data in (extra or {}).items():
            info = tarfile.TarInfo(name)
            info.size, info.mtime = len(data), int(time.time())
            tf.addfile(info, io.BytesIO(data))
    return buf.getvalue()


def _excluded(rel, patterns):
    """A path from a bundle's root is left out by `a/b` (that path and what's under it), `*/name` or `name` (any
    folder or file of that name)."""
    parts = rel.split("/")
    for p in patterns:
        name = p[2:] if p.startswith("*/") else p
        if "/" in name:
            if rel == name or rel.startswith(name + "/"):
                return True
        elif any(fnmatch.fnmatch(x, name) for x in parts):
            return True
    return False


def _dir_files(root, exclude):
    out = []
    for d, subdirs, files in os.walk(root):
        rel_d = os.path.relpath(d, root)
        subdirs[:] = [s for s in subdirs if not _excluded(os.path.normpath(os.path.join(rel_d, s)), exclude)]
        for f in files:
            rel = os.path.normpath(os.path.join(rel_d, f))
            if not _excluded(rel, exclude):
                out.append(rel)
    return sorted(out)


SERVED_KINDS = ("openviking", "workspace", "mem0")   # builds a VM serves from its own copy (`stores`)


def served_build(arm):
    """(spec, manifest) of an arm's build that a VM serves, else None; SystemExit for one no VM can serve."""
    b = arm.get("build") or {}
    if b.get("kind") in (None, "file", "files"):
        return None
    from evals import builds
    from evals.builds import memstore
    if b.get("kind") not in SERVED_KINDS:
        raise SystemExit(f"arm {arm['name']}: its {b.get('kind')} build isn't served on the VMs; run it --on local")
    s = builds.spec(b["spec"])
    if s["system"] == "memstore" and not memstore.local(s):
        raise SystemExit(f"arm {arm['name']}: {b['spec']} is a catalog workspace; only a `serve --local` store "
                         "(`store: local`) is shipped to the VMs")
    m = builds.built(s)
    if not m:
        raise SystemExit(f"arm {arm['name']}: {b['spec']} build {builds.build_id(s)} hasn't been made here "
                         f"(python -m evals build {b['spec']})")
    return s, m


def stores(arms):
    """{name: {path, sha256, dest}}: what the served arms' VMs need beyond the repo, each a local .tar.gz unpacked into
    `dest` on the VM. The same build read by two arms goes once."""
    from evals import workspaces
    from evals.builds import memstore, openviking
    out, engines = {}, {}
    for a in arms:
        got = served_build(a)
        if not got:
            continue
        s, m = got
        if s["system"] == "openviking":
            tar = openviking.archive(s, os.path.join(workspaces.WORK, "recorded"))
            want = m["archive"]["sha256"]
            if not os.path.exists(tar):
                raise SystemExit(f"arm {a['name']}: no {R.rel(tar)} here; `python -m evals build {s['ref']}` restores it")
            out[f"ov-{m['id']}"] = {"path": tar, "sha256": want, "dest": f"{openviking.VM_STORES}/openviking-{m['id']}"}
        elif s["system"] == "mem0-platform":
            # a Mem0 Platform store is hosted: the VM gets its documents (what a read prints), one file, sha-checked
            from evals.builds import mem0_hosted
            p = mem0_hosted.docs_path(s, os.path.join(workspaces.WORK, "recorded"))
            if not os.path.exists(p):
                raise SystemExit(f"arm {a['name']}: no {p} here; `python -m evals build {s['ref']}` fetches it")
            out[f"mem0p-{m['id']}"] = {"path": p, "sha256": m["docs"]["sha256"], "dest": mem0_hosted.vm_docs(m),
                                       "gz": True}
        elif s["system"] == "mem0":
            # a mem0 store: its folder, unpacked at the path it was made at (the adapter reads it there)
            st = m["store"]
            if not os.path.exists(st["archive"]):
                raise SystemExit(f"arm {a['name']}: no {st['archive']} here; `python -m evals build {s['ref']}` "
                                 "restores it from its durable copy")
            out[f"mem0-{m['id']}"] = {"path": st["archive"], "sha256": st["sha256"], "dest": st["path"]}
        else:
            st = m["store"]
            if not os.path.exists(st["archive"]):
                raise SystemExit(f"arm {a['name']}: no {st['archive']} here; `python -m evals build {s['ref']} "
                                 "--rebuild` makes it again (a new archive, so a new sha256 in its manifest)")
            out[f"ms-{m['id']}"] = {"path": st["archive"], "sha256": st["sha256"], "dest": st["path"]}
            # the Linux memstore of the store's lock (evals/memstore.lock, or the spec's own): one per session
            lx = memstore.lock(s)["linux"]
            if engines.setdefault("linux", (lx["sha256"], a["name"]))[0] != lx["sha256"]:
                raise SystemExit(f"arms {engines['linux'][1]} and {a['name']} read stores of two memstore builds; a "
                                 "VM serves one (run them in separate sessions)")
            out["memstore-linux"] = {**linux_bundle(lx), "dest": "/opt/evals/memstore"}
    return out


def linux_bundle(lx):
    """The lock's Linux memstore bundle (`memstore` and `models/`) as a .tar.gz beside it, made once."""
    src = os.path.expanduser(lx["bundle"])
    if not os.path.isfile(os.path.join(src, "memstore")):
        raise SystemExit(f"no Linux memstore at {src}/memstore: put the Linux ampup-memory binary there, named memstore, "
                         "with its models/ folder (evals/memstore.lock [linux])")
    if lx.get("sha256") and _sha(os.path.join(src, "memstore")) != lx["sha256"]:
        raise SystemExit(f"{src}/memstore isn't the Linux binary evals/memstore.lock pins")
    tar = src.rstrip("/") + ".tar.gz"
    if not os.path.exists(tar) or os.path.getmtime(tar) < max(os.path.getmtime(os.path.join(d, f))
                                                              for d, _, fs in os.walk(src) for f in fs):
        tmp = tar + ".part"
        with tarfile.open(tmp, "w:gz", compresslevel=1) as tf:
            tf.add(src, arcname=".")
        os.replace(tmp, tar)
    return {"path": tar, "sha256": _sha(tar)}


def _sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def data(bench):
    """{name: {path, sha256, dest, gz}}: the benchmark's dataset, when its `remote` block says `dataset: true`: a file
    the repo doesn't hold (LongMemEval-S's), checked here against the sha256 its spec pins. It goes through the bucket
    gzipped, once per content, and each VM unpacks it to the same path in its copy of the repo and checks it again."""
    if not (bench.get("remote") or {}).get("dataset"):
        return {}
    d = bench["dataset"]
    p = specs.path(d["path"])
    if not os.path.isfile(p):
        raise SystemExit(f"no {d['path']} here to ship: {bench['name']}'s adapter fetches it "
                         f"(python3 -m evals.adapters.{bench['adapter']} fetch)")
    if _sha(p) != d["sha256"]:
        raise SystemExit(f"{d['path']} isn't the dataset {bench['name']}'s spec pins (sha256 {d['sha256'][:12]}…)")
    return {"dataset": {"path": p, "sha256": d["sha256"], "dest": f"{WORK}/harness/{d['path']}", "gz": True}}


def shipped(bench, arms):
    """Everything a VM gets beyond the repo and the pool's bundles: the served arms' builds (`stores`) and the
    benchmark's dataset (`data`)."""
    return {**stores(arms), **data(bench)}


def _gzip(src, dst):
    """A file gzipped with no name or time in its header."""
    import gzip
    with open(src, "rb") as a, open(dst, "wb") as raw, gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as b:
        shutil.copyfileobj(a, b, 1 << 20)


def arm_paths(arm):
    """The repo files an arm reads on a VM: a file arm's build, its sections, a served arm's gateway and tools, its
    advice, and the inputs its build's id hashes (the runner checks the build there)."""
    b, sv, adv = arm.get("build") or {}, arm.get("serve") or {}, arm.get("advice") or {}
    out = [b["path"]] if b.get("kind") in ("file", "files") else []
    out += [sv[k] for k in ("insert", "gateway", "bin") if sv.get(k)]
    out += [adv[k] for k in ("path", "insert") if adv.get(k)]
    out += [p for p in [(arm.get("tau2") or {}).get("register")] if p]   # the module registering its tau2 config
    if b.get("spec"):
        from evals import builds
        out += list(builds.inputs(builds.spec(b["spec"])))
    return out


def bundles(bench, arms, pool, extra=()):
    """{name: tar.gz bytes}: `repo` (the pool's repo paths, what each arm reads, `arm_paths`, and `extra`: a retry's
    session rows), and each of the pool's bundles."""
    paths = list(pool["repo"]) + [p for a in arms for p in arm_paths(a)] + list(extra)
    pin = json.dumps(SS.git_pin(R.ROOT), indent=1).encode()
    out = {"repo": _tar(R.ROOT, _ls(paths, R.ROOT), {SS.PIN_FILE: pin})}
    for name, b in (pool.get("bundles") or {}).items():
        src = os.path.join(R.ROOT, b.get("from", name))
        if not os.path.isdir(src):
            raise SystemExit(f"pool bundle {name}: no {R.rel(src)} here to ship")
        extra = {}
        if os.path.exists(os.path.join(src, ".git")):
            p = SS.git_pin(src)
            # the harness's patches, checked here, where its git is: the VM's copy has none
            p["patches"] = {x: "applied" if _run(["git", "-C", src, "apply", "--check", "-R", os.path.join(R.ROOT, x)],
                                                  check=False).returncode == 0 else "not applied"
                            for x in (bench.get("harness") or {}).get("patches") or []}
            extra[SS.PIN_FILE] = json.dumps(p, indent=1).encode()
        out[name] = _tar(src, _dir_files(src, b.get("exclude") or []), extra)
    return out


def secrets(pool):
    """{path: contents}: the pool's secret files, each holding OPENROUTER_API_KEY alone (evals.keys refuses any other
    key, naming the file and the key). They go to the VMs over ssh, never through the bucket."""
    out = {}
    for s in pool.get("secrets") or []:
        p = os.path.join(R.ROOT, s)
        if not os.path.exists(p):
            raise SystemExit(f"pool secret {s}: not found here; the shards need it")
        with open(p, "rb") as f:
            out[s] = f.read()
    keys.check(out)
    return out


SECRETS = ".evals-secrets"                 # on a VM, beside the repo's copy (WORK/harness): each a file of one token
MEM0_KEY = f"{SECRETS}/mem0.key"
CLAUDE_TOKEN = f"{SECRETS}/claude-oauth-token"


def _token(path, what):
    """A file's one token (bytes, newline-ended), refused unless the file holds that alone. An error names the file,
    never the value."""
    if not os.path.isfile(path):
        raise SystemExit(f"no {path} here: {what}")
    got = open(path, "rb").read().strip()
    if not got or not re.fullmatch(rb"[A-Za-z0-9._~+/=-]+", got):
        raise SystemExit(f"{path} should hold one token alone ({what})")
    return got + b"\n"


def other_secrets(arms, model):
    """{path: contents}: what a run needs beyond the pool's OPENROUTER_API_KEY, each a file of one token, sent over ssh
    with the pool's secrets (`prepare`: root's or the user's only, never through the bucket or on a command line), to
    WORK/harness/<path>:
    - the Mem0 Platform key (evals/mem0_platform.py KEY_FILE), when an arm's build is hosted there (`system:
      mem0-platform`): its gateway searches mem0 with it, read from the file (evals/adapters/orca.py), and nothing
      else on the VM reads it;
    - a Claude Code subscription's OAuth token (`shim_on_vm.token_secret` in evals/models.yaml), when the model's shim
      runs on each VM: that shim gets it in its own environment (evals/adapters/orca.py start_shim), and nothing else
      does; or when the model is Claude Code itself (`agent: claude-code`, `claude_code.token_secret`): each Harbor
      job gets it in its environment, and so the agent's container (evals/adapters/orca.py launcher)."""
    out = {}
    from evals import builds
    for a in arms:
        b = a.get("build") or {}
        if b.get("spec") and b.get("kind") == "mem0" and builds.spec(b["spec"])["system"] == "mem0-platform":
            from evals import mem0_platform
            out[MEM0_KEY] = _token(mem0_platform.KEY_FILE, f"arm {a['name']} searches the Mem0 Platform with its key")
    cc = (model or {}).get("claude_code") if (model or {}).get("agent") == "claude-code" else None
    if cc:
        out[CLAUDE_TOKEN] = _token(os.path.expanduser(cc["token_secret"]),
                                   f"model {model['name']} runs Claude Code in each task container on that "
                                   "subscription's OAuth token (`claude setup-token`)")
    sv = (model or {}).get("shim_on_vm")
    if sv:
        out[CLAUDE_TOKEN] = _token(os.path.expanduser(sv["token_secret"]),
                                   f"model {model['name']}'s shim on each VM answers with that subscription's OAuth "
                                   "token (`claude setup-token`)")
    return out


def run_secrets(pool, arms, model):
    """Everything secret a run's VMs get: the pool's files (OPENROUTER_API_KEY alone, `secrets`) and `other_secrets`."""
    return {**secrets(pool), **other_secrets(arms, model)}


def check_local_secrets(bench):
    """A run here (the runner's preflight, a VM's shard included) refuses a benchmark pool's secret file that holds a
    key other than OPENROUTER_API_KEY. A file that isn't here is skipped: the run reads its key elsewhere."""
    r = bench.get("remote") or {}
    pool = config()["pools"].get(r.get("pool")) or {}
    keys.check_paths([(s, os.path.join(R.ROOT, s)) for s in pool.get("secrets") or []])


def _gs(benchmark, session):
    return f"{config()['bucket']}/{benchmark}/{_label(session)}"


def ensure_bucket():
    c = config()
    if _run(["gcloud", "storage", "buckets", "describe", c["bucket"], "--project", c["project"]], check=False).returncode:
        _run(["gcloud", "storage", "buckets", "create", c["bucket"], "--project", c["project"], "--location", c["region"],
              "--uniform-bucket-level-access"])
        rule = json.dumps({"rule": [{"action": {"type": "Delete"}, "condition": {"age": 7}}]})
        with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as f:
            f.write(rule)
        _run(["gcloud", "storage", "buckets", "update", c["bucket"], "--lifecycle-file", f.name])
        os.unlink(f.name)


FRESH_DAYS = 4   # a store uploaded longer ago than this goes up again: the bucket deletes objects after 7 days


def _fresh(obj):
    r = _run(["gcloud", "storage", "objects", "describe", obj, "--format", "value(creation_time)"], check=False)
    if r.returncode or not r.stdout.strip():
        return False
    t = datetime.datetime.fromisoformat(r.stdout.decode().strip().replace("Z", "+00:00"))
    return (datetime.datetime.now(datetime.timezone.utc) - t).days < FRESH_DAYS


def ship(benchmark, session, blobs, files=None, out=print):
    """The bundles into the session's folder in the bucket, and each store (`files`) once per content into stores/,
    copied from there into the session's folder."""
    gs = _gs(benchmark, session)
    with tempfile.TemporaryDirectory() as d:
        for name, data in blobs.items():
            with open(os.path.join(d, f"{name}.tgz"), "wb") as f:
                f.write(data)
        _run(["gcloud", "storage", "cp", *[os.path.join(d, f"{n}.tgz") for n in blobs], gs + "/in/"], timeout=1800)
    for name, f in (files or {}).items():
        ext = _ext(f)
        obj = f"{config()['bucket']}/stores/{f['sha256']}.{ext}"
        if not _fresh(obj):
            out(f"  uploading {name} ({os.path.getsize(f['path']) / 1e6:.0f} MB{', gzipped' if f.get('gz') else ''})")
            if f.get("gz"):   # named by the file's own sha256, which the VM checks once it is unpacked
                with tempfile.TemporaryDirectory() as d:
                    _gzip(f["path"], os.path.join(d, f"{name}.gz"))
                    _run(["gcloud", "storage", "cp", os.path.join(d, f"{name}.gz"), obj], timeout=3600)
            else:
                _run(["gcloud", "storage", "cp", f["path"], obj], timeout=3600)
        _run(["gcloud", "storage", "cp", obj, f"{gs}/in/{name}.{ext}"], timeout=1800)
    return gs


def _ext(f):
    return "gz" if f.get("gz") else "tgz"


def prepare(vm, pool, gs, blobs, secret, files=None):
    """On one VM: fetch the bundles, put the secrets, run the pool's setup as root, unpack each store (`files`) where
    it is served from, and own it all as the user. The setup runs detached on the VM and is polled, so an ssh
    connection that drops doesn't stop it."""
    user = config()["user"]
    q = shlex.quote
    deadline = time.time() + SSH_READY_S
    while True:
        try:
            ssh(vm, "true", timeout=120, tries=1)
            break
        except RemoteError:
            if time.time() > deadline or vm_status(vm) in GONE:
                raise
            time.sleep(10)
    lines = ["set -euo pipefail", f"rm -rf {WORK}/in {WORK}/harness {WORK}/run.log {WORK}/run.pid {WORK}/prepared",
             f"mkdir -p {WORK}/in {WORK}/harness", f"gcloud storage cp -r {q(gs + '/in/*')} {WORK}/in/ -q",
             f"tar xzf {WORK}/in/repo.tgz -C {WORK}/harness"]
    for name, b in (pool.get("bundles") or {}).items():
        dest = f"{WORK}/harness/{b.get('to', name)}"
        lines += [f"mkdir -p {q(dest)}", f"tar xzf {WORK}/in/{name}.tgz -C {q(dest)}"]
    # The pool's setup, given 15 minutes and a second try: a spot VM's first downloads sometimes stall.
    setup = f"ROOT={WORK}/harness timeout 900 bash {WORK}/harness/{pool['setup']}"
    for name, f in (files or {}).items():
        if f.get("gz"):
            # one file (a dataset into the VM's copy of the repo, a mem0 build's documents): unpacked, then checked by
            # its own sha256
            gz, part = f"{WORK}/in/{name}.gz", f"{f['dest']}.part"
            lines += [f"mkdir -p {q(os.path.dirname(f['dest']))}", f"gunzip -c {gz} > {q(part)}",
                      f"echo {q(f['sha256'] + '  ' + part)} | sha256sum -c --quiet", f"mv {q(part)} {q(f['dest'])}",
                      f"rm -f {gz}"]
            continue
        # checked, then unpacked where it is served from; a memstore store at the absolute path it was made at
        tgz = f"{WORK}/in/{name}.tgz"
        lines += [f"echo {q(f['sha256'] + '  ' + tgz)} | sha256sum -c --quiet", f"rm -rf {q(f['dest'])}",
                  f"mkdir -p {q(f['dest'])}", f"tar xzf {tgz} -C {q(f['dest'])} --no-same-owner", f"rm -f {tgz}",
                  f"chown -R {user}:{user} {q(f['dest'])}"]
    lines += [f"chown -R {user}:{user} {WORK}", f"{setup} || {setup}", f"chown -R {user}:{user} {WORK}/harness",
              f"touch {WORK}/prepared"]   # the last step: a VM without it was cut off while it was set up
    script = "rm -f /tmp/evals-prepare.rc\n( " + "\n".join(lines) + "\n) > /tmp/evals-prepare.log 2>&1\n" \
             "echo $? > /tmp/evals-prepare.rc\n"
    ssh(vm, "cat > /tmp/evals-prepare.sh", data=script.encode(), timeout=120)
    ssh(vm, "sudo setsid nohup bash /tmp/evals-prepare.sh > /dev/null 2>&1 < /dev/null &", timeout=120)
    t0 = time.time()
    while True:
        time.sleep(15)
        if vm_status(vm) in GONE:   # preempted while it set up: the caller starts it again (_survive)
            raise RemoteError(f"{vm['name']} stopped while it was set up")
        got = ssh(vm, "cat /tmp/evals-prepare.rc 2>/dev/null; echo; tail -4 /tmp/evals-prepare.log 2>/dev/null",
                  timeout=120, check=False).decode(errors="replace")
        rc = got.split("\n", 1)[0].strip()
        if rc == "0":
            break
        if rc:
            raise RemoteError(f"{vm['name']}: setup failed ({rc}):\n{got.split(chr(10), 1)[1].strip()[-800:]}")
        if time.time() - t0 > 2400:
            raise RemoteError(f"{vm['name']}: setup still running after 40 minutes")
    for path, data in secret.items():
        dst = f"{WORK}/harness/{path}"
        ssh(vm, f"mkdir -p {q(os.path.dirname(dst))} && umask 077 && cat > {q(dst)}", data=data, timeout=120)


def _survive(vm, step, out=print, tries=4):
    """Run a step on a VM; if the VM was preempted meanwhile (a spot VM can go within minutes of being made), start
    it again and run the step again. Every step sent this way is safe to run twice."""
    for attempt in range(tries):
        try:
            return step()
        except RemoteError:
            st = vm_status(vm)
            if attempt + 1 == tries or st not in GONE + ("UNREACHABLE",):
                raise
            out(f"  {vm['name']} was {st.lower()} (spot preemption) while it was set up; starting it again")
            while vm_status(vm) == "STOPPING":
                time.sleep(10)
            c = config()
            _run(["gcloud", "compute", "instances", "start", vm["name"], "--project", c["project"], "--zone",
                  vm["zone"]], check=False, timeout=900)


# --- a model served on this laptop (sonnet55-sub: evals/claude_shim.py), reached from each VM through a reverse tunnel

TUNNELS = {}   # VM name -> the ssh process holding its tunnel


def tunnel_port(args):
    """The port of the run's model if this laptop serves it (`tunnel` in evals/models.yaml), else None."""
    return specs.model(args["model"]).get("tunnel") if args.get("model") else None


def served_here(port):
    """True when something answers HTTP on this laptop's 127.0.0.1:<port> (the shim says 404 to a GET)."""
    try:
        urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=5)
    except urllib.error.HTTPError:
        return True
    except OSError:
        return False
    return True


def tunnel_command(vm, port):
    """ssh through IAP, forwarding the VM's 127.0.0.1:<port> to this laptop's, and nothing else."""
    c = config()
    return ["gcloud", "compute", "ssh", f"{c['user']}@{vm['name']}", "--project", c["project"], "--zone", vm["zone"],
            "--tunnel-through-iap", "--quiet", "--", "-N", "-R", f"{port}:127.0.0.1:{port}",
            "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3", "-o", "ExitOnForwardFailure=yes"]


def tunnel(vm, port, out=print, tries=30):
    """Keep the VM's tunnel up: a running one is left alone, else one is opened and waited for until the VM gets the
    laptop's server through it."""
    p = TUNNELS.get(vm["name"])
    if p and p.poll() is None:
        return p
    if not served_here(port):
        raise RemoteError(f"nothing answers on 127.0.0.1:{port} here: start `python3 -m evals.claude_shim --port {port}`")
    p = TUNNELS[vm["name"]] = subprocess.Popen(tunnel_command(vm, port), stdin=subprocess.DEVNULL,
                                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                               start_new_session=True)
    for _ in range(tries):
        time.sleep(2)
        if p.poll() is not None:
            break
        got = ssh(vm, f"curl -s -o /dev/null -w '%{{http_code}}' http://127.0.0.1:{port}/ || true", timeout=120,
                  check=False, tries=1)
        if got.strip() == b"404":
            out(f"  {vm['name']}: tunnel to this laptop's 127.0.0.1:{port} up")
            return p
    untunnel(vm)
    raise RemoteError(f"{vm['name']}: the tunnel to this laptop's 127.0.0.1:{port} didn't come up")


def untunnel(vm):
    p = TUNNELS.pop(vm["name"], None)
    if p and p.poll() is None:
        p.terminate()


def tunnel_carries(vm, port):
    """True when the VM gets this laptop's server through its tunnel, False when it doesn't, None when the VM couldn't
    be asked. A tunnel's process can live on while its IAP connection carries nothing (2026-11-03: both of a run's
    tunnels for 35 minutes, every trial waiting on a call), so its process alone doesn't say it is up."""
    try:
        got = ssh(vm, f"echo TUNNEL:$(curl -s -m 20 -o /dev/null -w '%{{http_code}}' http://127.0.0.1:{port}/)",
                  timeout=120, check=False, tries=1)
    except RemoteError:
        return None
    m = re.search(rb"TUNNEL:(\d+)", got)
    return None if not m else m.group(1) == b"404"


def retunnel(vm, port, out=print):
    """Close a VM's tunnel at both ends, whichever process opened it, so a new one can take the VM's port; then open
    it again."""
    untunnel(vm)
    _run(["pkill", "-f", f"@{vm['name']} .*-R {port}:"], check=False, tries=1)
    ssh(vm, f"p=$(sudo ss -ltnp | grep -oE '127[.]0[.]0[.]1:{port}[^0-9].*pid=[0-9]+' | grep -oE 'pid=[0-9]+' | "
            f"cut -d= -f2 | head -1); [ -z \"$p\" ] || sudo kill $p", timeout=120, check=False, tries=2)
    time.sleep(2)
    return tunnel(vm, port, out)


def run_command(benchmark, args, shard, k, python="python3"):
    """The shard's `evals run`, as the VM runs it."""
    a = [python, "-u", "-m", "evals", "run", benchmark, "--arms", ",".join(args["arms"]), "--model", args["model"],
         "--session", args["session"], "--shard", f"{shard}/{k}", "--workers", str(args["workers"]), "--on", "local"]
    for flag, key in (("--size", "size"), ("--tasks", "tasks"), ("--runs", "runs"), ("--customer", "customer"),
                      ("--limit", "limit"), ("--baseline", "baseline")):
        if args.get(key):
            a += [flag, str(args[key])]
    if args.get("allow_unpinned"):
        a.append("--allow-unpinned")
    return " ".join(shlex.quote(x) for x in a)


def start_command(benchmark, args, k, shard, python="python3", root=False):
    """The shell command that starts a shard, unless it's running already (so a retried ssh doesn't start it twice). It
    runs in bash (as root for a pool whose harness is root's, ORCA-bench's disk) with every key-like variable but
    OPENROUTER_API_KEY unset first (evals.keys.SCRUB_SH): the run's only key comes from the pool's secret file."""
    cmd = run_command(benchmark, args, shard, k, python)
    go = f"{keys.SCRUB_SH}; EVALS_ON_VM=1 setsid nohup {cmd} >> {WORK}/run.log 2>&1 < /dev/null & echo $! > {WORK}/run.pid"
    go = ("sudo " if root else "") + "bash -c " + shlex.quote(go)
    return (f"cd {WORK}/harness && {{ ps -p $(cat {WORK}/run.pid 2>/dev/null || echo 0) >/dev/null 2>&1 || "
            f"{{ {go}; }}; }}")


def start(vm, benchmark, args, k, python="python3", root=False):
    """Start the shard on its VM (start_command), its tunnel first if the run's model is served here."""
    port = tunnel_port(args)
    if port:
        tunnel(vm, port)
    ssh(vm, start_command(benchmark, args, k, vm["shard"], python, root))


def shard_state(vm, benchmark, session):
    """{status, alive, rows, done, log}: the VM's state and its shard's."""
    st = vm_status(vm)
    if st != "RUNNING":
        return {"status": st, "alive": False, "rows": None, "done": False, "log": ""}
    sdir = f"{WORK}/harness/results/{benchmark}/{session}"
    out = ssh(vm, f"cd {WORK}; ps -p $(cat run.pid 2>/dev/null || echo 0) >/dev/null 2>&1 && echo ALIVE || echo EXITED; "
                  f"cat {shlex.quote(sdir)}/*.jsonl 2>/dev/null | grep -c . || true; "
                  f"grep -q '^done:' run.log 2>/dev/null && echo DONE || echo NOT_DONE; tail -5 run.log 2>/dev/null",
              timeout=180, check=False).decode(errors="replace").splitlines()
    if not out or out[0] not in ("ALIVE", "EXITED"):   # ssh didn't get through: say nothing about the shard
        return {"status": "UNREACHABLE", "alive": True, "rows": None, "done": False, "log": ""}
    alive = out[0] == "ALIVE"
    rows = int(out[1]) if len(out) > 1 and out[1].strip().isdigit() else 0
    rows = max(0, rows - vm.get("rows_shipped", 0))   # a retry's VM has the session's rows from the start
    done = len(out) > 2 and out[2] == "DONE" and not alive
    return {"status": st, "alive": alive, "rows": rows, "done": done, "log": "\n".join(out[3:])}


def upload(vm, benchmark, session, gs):
    """The shard's session folder, from its VM to the bucket (the first half of `collect`)."""
    sdir = f"{WORK}/harness/results/{benchmark}/{session}"
    obj = f"{gs}/out/shard-{vm['shard']}.tgz"
    # a shard that stopped before its first row has no folder: it comes back empty
    ssh(vm, f"sudo mkdir -p {shlex.quote(sdir)} && cd {shlex.quote(sdir)} && sudo tar czf - . | "
            f"gcloud storage cp - {shlex.quote(obj)} -q", timeout=3600)


def download(vm, gs, into):
    """The shard's uploaded folder, from the bucket, unpacked into `into` (the second half of `collect`)."""
    obj = f"{gs}/out/shard-{vm['shard']}.tgz"
    local = os.path.join(into, f"shard-{vm['shard']}.tgz")
    _run(["gcloud", "storage", "cp", obj, local, "-q"], timeout=3600)
    dst = os.path.join(into, f"shard-{vm['shard']}")
    os.makedirs(dst, exist_ok=True)
    with tarfile.open(local) as tf:
        for m in tf.getmembers():
            if m.name.startswith("/") or ".." in m.name.split("/") or not (m.isfile() or m.isdir()):
                raise RemoteError(f"shard {vm['shard']}: unexpected {m.name} in its results")
        tf.extractall(dst)
    return dst


def collect(vm, benchmark, session, gs, into):
    """The shard's session folder, through the bucket, unpacked into `into`."""
    if not vm.get("released"):
        upload(vm, benchmark, session, gs)
    return download(vm, gs, into)


def release(vm, benchmark, session, gs, out=print):
    """A VM whose shard is done: its folder goes to the bucket and the VM is deleted, while the other shards run on.
    `collect` then takes its folder from the bucket."""
    upload(vm, benchmark, session, gs)
    untunnel(vm)
    delete([vm], out)
    vm["released"], vm["released_at"] = True, SS.now()


def merge(benchmark, session, shard_dirs, arms):
    """Each shard's files into results/<benchmark>/<session>/: rows appended per arm, the rest copied (shards' traces
    are disjoint, and their manifests are tagged)."""
    sdir = SS.session_dir(benchmark, session)
    os.makedirs(sdir, exist_ok=True)
    for d in shard_dirs:
        for root, _, files in os.walk(d):
            for f in sorted(files, key=lambda x: [int(t) if t.isdigit() else t for t in re.split(r"(\d+)", x)]):
                src = os.path.join(root, f)
                rel = os.path.relpath(src, d)
                dst = os.path.join(sdir, rel)
                if os.path.dirname(rel) == "" and f.endswith(".jsonl"):
                    with open(src) as a, open(dst, "a") as b:
                        b.write(a.read())
                    continue
                os.makedirs(os.path.dirname(dst), exist_ok=True)
                m = re.fullmatch(r"(manifest-.+-)(\d+)\.json", rel)
                if os.path.exists(dst) and not filecmp.cmp(src, dst, shallow=False) and m:
                    # a shard run again (`retry`) numbers its manifests from 1: each is the shard's next one here
                    n = int(m.group(2))
                    while os.path.exists(os.path.join(sdir, f"{m.group(1)}{n}.json")):
                        n += 1
                    dst = os.path.join(sdir, f"{m.group(1)}{n}.json")
                elif os.path.exists(dst) and not filecmp.cmp(src, dst, shallow=False):
                    # two shards wrote the same name (a per-VM log): each keeps its own, tagged with its shard
                    dst = f"{dst}.{os.path.basename(d.rstrip(os.sep))}"
                shutil.copy2(src, dst)
    runner._rewrite(benchmark, session, arms)


# --- the run

def state_path(benchmark, session):
    return os.path.join(SS.session_dir(benchmark, session), "remote.json")


def _save(st):
    p = state_path(st["benchmark"], st["session"])
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "w") as f:
        json.dump(st, f, indent=1)
        f.write("\n")


def load(benchmark, session):
    p = state_path(benchmark, session)
    if not os.path.exists(p):
        raise SystemExit(f"no remote run for {benchmark} session {session} (no {R.rel(p)})")
    with open(p) as f:
        return json.load(f)


def launch(benchmark, arm_names, model_name, size=None, split=None, runs=None, session=None, customer_name=None,
           workers=None, allow_unpinned=False, limit=None, detach=False, dry_run=False, vms=None, baseline=None,
           out=print):
    """Split a run across spot VMs, start every shard, and (unless detached) watch it to the end. `baseline` names a
    custom run's baseline among its arms, as `runner.run` takes it; each shard is run with it."""
    bench = specs.benchmark(benchmark)
    r = remote_spec(bench)
    pool = config()["pools"][r["pool"]]
    label, split_, runs_, base = runner.resolve_size(bench, size, split, runs)
    if baseline:
        if label != "custom":
            raise SystemExit(f"a {label} run's baseline is {base}, the benchmark's; only a custom run (a split it "
                             "names) names its own")
        base = baseline
    if base not in arm_names:
        raise SystemExit(f"{benchmark}'s baseline arm {base!r} runs in every {label} session; add it to --arms")
    arms = [specs.arm(bench, n) for n in arm_names]
    keys.check_arms(arms)   # no recorded-only arm or build, nothing but OpenRouter (evals/keys.py)
    model = specs.model(model_name)
    specs.check_openrouter(bench, model, specs.customer(bench, customer_name), arms)
    files = shipped(bench, arms)   # refuses a build no VM can serve, or a dataset that isn't the one pinned
    # OPENROUTER_API_KEY alone, and what the arms or the model name (`other_secrets`), checked before anything is made
    # or shipped (a dry run too)
    secret = run_secrets(pool, arms, model)
    tasks = specs.tasks(bench, split_)
    tasks = tasks[:limit] if limit else tasks
    units = len({runner._unit(bench, t) for t in tasks})
    plan = r.get(label if label in specs.SIZES else "mini") or {}
    k = max(1, min(int(vms or plan.get("vms", 1)), units))
    workers = workers or int(plan.get("workers", 8))
    session = session or f"{SS.now()[:10]}-{label}-{'-'.join(arm_names)}"
    if os.path.exists(state_path(benchmark, session)):
        raise SystemExit(f"session {session} already has a remote run; `python -m evals remote watch {benchmark} "
                         f"--session {session}` picks it up")
    out(f"{benchmark} · {label} run on {k} spot {pool['machine']} VMs ({r['pool']} pool) · session {session} · "
        f"{len(arms)} arms × {len(tasks)} tasks × {runs_} runs, {workers} workers each")
    for i in range(1, k + 1):
        n = len(runner.shard_of(bench, tasks, (i, k)))
        out(f"  shard {i}/{k}: {n} tasks")
    if dry_run:
        return {"session": session, "vms": k, "manifest": None}
    args = {"arms": arm_names, "model": model_name, "session": session, "workers": workers, "customer": customer_name,
            "allow_unpinned": allow_unpinned, "limit": limit,
            **({"size": label} if label in specs.SIZES else {"tasks": split_, "runs": runs_}),
            **({"baseline": baseline} if baseline else {})}
    blobs = bundles(bench, arms, pool)
    ensure_bucket()
    gs = ship(benchmark, session, blobs, files, out)
    out(f"  shipped {', '.join(f'{n} ({len(b) / 1e6:.0f} MB)' for n, b in blobs.items())}"
        + "".join(f", {n} ({os.path.getsize(f['path']) / 1e6:.0f} MB)" for n, f in files.items()) + f" to {gs}")
    st = {"benchmark": benchmark, "session": session, "size": label, "baseline": base, "pool": r["pool"],
          "machine": pool["machine"], "bucket": gs, "args": args, "model_llm": model["llm"], "k": k,
          "started_at": SS.now(), "vms": [], "state": "making VMs",
          "stores": {n: {k: f[k] for k in ("sha256", "dest")} for n, f in files.items()}}
    _save(st)
    _up(st, pool, gs, blobs, secret, files, out)
    out(f"  started; `python -m evals remote watch {benchmark} --session {session}` follows it from anywhere")
    if detach:
        return {"session": session, "vms": k, "state": "running"}
    return watch(benchmark, session, out=out)


def _up(st, pool, gs, blobs, secret, files, out=print, shards=None, round_=0, vm_extra=None):
    """Make the run's VMs (one per shard, or per shard of `shards`), set them up and start their shards, all at once.
    A VM that a spot preemption keeps from either is left to `watch`, which sets it up and starts its shard again when
    it is back; only a run none of whose VMs could be set up stops, and its VMs are deleted."""
    benchmark, session, args, k = st["benchmark"], st["session"], st["args"], st["k"]
    try:
        st["vms"] = [dict(v, **(vm_extra or {})) for v in create(benchmark, session, st["pool"], k, out, shards=shards,
                                                                   round_=round_)]
        _save(st)
        n = len(st["vms"])
        def attempt(v, step):
            try:
                _survive(v, step, out)
            except RemoteError as e:
                return e
        with ThreadPoolExecutor(max_workers=n) as pool_:
            failed = list(pool_.map(lambda v: attempt(v, lambda: prepare(v, pool, gs, blobs, secret, files)),
                                    st["vms"]))
        if all(failed):
            raise failed[0]
        for v, e in zip(st["vms"], failed):
            if e:
                out(f"  {v['name']}: not set up yet ({str(e)[:200]}); `remote watch` sets it up again")
        out(f"  {sum(not e for e in failed)} of {n} VMs set up")
        st["python"], st["root"] = pool.get("python", "python3"), pool.get("run_as") == "root"
        with ThreadPoolExecutor(max_workers=n) as pool_:
            unstarted = list(pool_.map(lambda v, e: e or attempt(v, lambda: start(v, benchmark, args, k, st["python"],
                                                                                    st["root"])),
                                       st["vms"], failed))
        for v, e in zip(st["vms"], unstarted):
            v["starts"] = 1
            if e:
                out(f"  {v['name']}: its shard didn't start ({str(e)[:200]}); `remote watch` starts it again")
        st["state"] = "running"
        _save(st)
    except BaseException:
        st["state"] = "failed to start"
        _save(st)
        out(f"  couldn't start; deleting the VMs (`python -m evals remote down {benchmark} --session {session}` if any remain)")
        if st["vms"]:
            delete(st["vms"], out)
        raise


def failed_rows(benchmark, session, model_llm):
    """The (task, arm, run)s of a session that failed for infrastructure after their retries and never scored: no
    metric has a value, and the row isn't waiting for the judge (a pending row ran)."""
    from evals import infra
    ok, bad = set(), set()
    for r in R.load(benchmark, session):
        if r["model"] == model_llm:
            k = (r["task"], r["arm"], r["run"])
            (ok if any(v is not None for v in r["metrics"].values()) or infra.pending(r) else bad).add(k)
    return sorted(bad - ok)


def never_ran(benchmark, session, st):
    """The (task, arm, run)s the session was to run that have no row at all: a shard that stopped without finishing."""
    bench = specs.benchmark(benchmark)
    args = st["args"]
    _, split_, runs, _ = runner.resolve_size(bench, args.get("size"), args.get("tasks"), args.get("runs"))
    tasks = specs.tasks(bench, split_)
    tasks = tasks[:args["limit"]] if args.get("limit") else tasks
    have = {(r["task"], r["arm"], r["run"]) for r in R.load(benchmark, session) if r["model"] == st["model_llm"]}
    return sorted((t, a, n) for t in tasks for a in args["arms"] for n in range(runs) if (t, a, n) not in have)


def retry(benchmark, session, detach=False, dry_run=False, workers=None, out=print):
    """A collected session's failed rows run again on fresh VMs, into the same session (step 6 above). `workers`: trials
    at a time on each VM, if not the run's (fewer on a VM whose failures were the setup's: a cold disk)."""
    st = load(benchmark, session)
    if not st["state"].startswith("collected"):
        raise SystemExit(f"session {session} is {st['state']}: `python -m evals remote watch {benchmark} --session "
                         f"{session}` finishes it first")
    bench = specs.benchmark(benchmark)
    failed = failed_rows(benchmark, session, st["model_llm"])
    never = never_ran(benchmark, session, st)
    if not failed and not never:
        out(f"{benchmark} · session {session}: no failed row to run again")
        return None
    if workers:
        st["args"] = dict(st["args"], workers=int(workers))
    args, k = st["args"], st["k"]
    _, split_, _, _ = runner.resolve_size(bench, args.get("size"), args.get("tasks"), args.get("runs"))
    tasks = specs.tasks(bench, split_)
    tasks = tasks[:args["limit"]] if args.get("limit") else tasks
    need = {t for t, _, _ in failed + never}
    shards = [i for i in range(1, k + 1) if need & set(runner.shard_of(bench, tasks, (i, k)))]
    round_ = len(st.get("rounds") or []) + 1
    out(f"{benchmark} · session {session} · retry {round_}: {len(failed)} failed rows"
        + (f" and {len(never)} that never ran" if never else "")
        + f" ({len(need)} tasks, {len({a for _, a, _ in failed + never})} arms) on {len(shards)} spot {st['machine']} "
        f"VMs, shard{'s' if len(shards) > 1 else ''} {', '.join(map(str, shards))} of {k}")
    if dry_run:
        return {"session": session, "failed": failed, "shards": shards, **({"never_ran": never} if never else {})}
    pool = config()["pools"][st["pool"]]
    arms = [specs.arm(bench, a) for a in args["arms"]]
    keys.check_arms(arms)
    files, secret = shipped(bench, arms), run_secrets(pool, arms, specs.model(args["model"]))
    sdir = SS.session_dir(benchmark, session)
    rows = [R.rel(os.path.join(sdir, f"{a}.jsonl")) for a in args["arms"] if os.path.exists(os.path.join(sdir, f"{a}.jsonl"))]
    shipped_rows = sum(1 for _ in R.load(benchmark, session))
    blobs = bundles(bench, arms, pool, extra=rows)
    gs = ship(benchmark, session, blobs, files, out)
    st.setdefault("rounds", []).append({x: st.get(x) for x in ("started_at", "collected_at", "vm_minutes", "vms")})
    for x in ("collected_at", "vm_minutes", "summary"):
        st.pop(x, None)
    st.update(started_at=SS.now(), state="making VMs", vms=[], bucket=gs,
              retry={"round": round_, "failed": len(failed), "shards": shards, "workers": args["workers"],
                     **({"never_ran": len(never)} if never else {})})
    _save(st)
    _up(st, pool, gs, blobs, secret, files, out, shards=shards, round_=round_, vm_extra={"rows_shipped": shipped_rows})
    out(f"  started; `python -m evals remote watch {benchmark} --session {session}` follows it from anywhere")
    if detach:
        return {"session": session, "vms": len(shards), "state": "running"}
    return watch(benchmark, session, out=out)


def watch(benchmark, session, keep=False, out=print):
    """Follow a remote run to the end: restart preempted VMs, then collect, merge, report and delete."""
    st = load(benchmark, session)
    if st["state"] == "collected":
        return report.show(benchmark, session, st["model_llm"], st["args"]["arms"], st["baseline"], st["size"], out=out)
    total = None
    port = tunnel_port(st["args"])
    while True:
        gone = {"status": "RELEASED", "alive": False, "rows": None, "done": True, "log": ""}
        with ThreadPoolExecutor(max_workers=len(st["vms"])) as pool_:
            states = list(pool_.map(lambda v: dict(gone, rows=v.get("rows")) if v.get("released")
                                    else shard_state(v, benchmark, session), st["vms"]))
        line = []
        for i, (v, s) in enumerate(zip(st["vms"], states)):
            if s["status"] == "RUNNING" and not s["alive"] and not s["done"] and v.get("starts", 1) < 6:
                # Up, but its shard isn't running and didn't finish: it was cut off (a preemption between two polls,
                # or during its setup). Set it up again if its setup didn't finish, and start its shard again.
                out(f"  {v['name']}: its shard stopped without finishing; starting it again")
                try:
                    # set up again only a VM whose setup never finished, so it has no rows to lose
                    if not s["rows"] and ssh(v, f"test -f {WORK}/prepared && echo yes || echo no", timeout=120,
                                             check=False).decode().strip() == "no":
                        bench_ = specs.benchmark(benchmark)
                        pool = config()["pools"][st["pool"]]
                        arms_ = [specs.arm(bench_, a) for a in st["args"]["arms"]]
                        prepare(v, pool, st["bucket"], {}, run_secrets(pool, arms_, specs.model(st["args"]["model"])),
                                shipped(bench_, arms_))
                    start(v, benchmark, st["args"], st["k"], st.get("python", "python3"), st.get("root", False))
                    v["starts"] = v.get("starts", 1) + 1
                    _save(st)
                    s = states[i] = dict(s, alive=True)
                except RemoteError as e:
                    out(f"  {v['name']}: {e}")
            if s["status"] in ("TERMINATED", "STOPPED", "SUSPENDED") and v.get("starts", 1) < 6:
                out(f"  {v['name']} was {s['status'].lower()} (spot preemption); starting it again")
                c = config()
                _run(["gcloud", "compute", "instances", "start", v["name"], "--project", c["project"], "--zone", v["zone"]],
                     check=False, timeout=900)
                try:
                    start(v, benchmark, st["args"], st["k"], st.get("python", "python3"), st.get("root", False))
                    v["starts"] = v.get("starts", 1) + 1
                    _save(st)
                except RemoteError as e:
                    out(f"  {v['name']}: {e}")
            if port and s["status"] == "RUNNING" and s["alive"] and not s["done"]:
                # A tunnel that doesn't carry the laptop's server opens again: at once if its process is gone (a VM
                # started again, a lost connection), on the second poll in a row if it lives on stalled. A VM that
                # can't be asked (None) changes nothing.
                try:
                    ok = tunnel_carries(v, port)
                    p = TUNNELS.get(v["name"])
                    v["tunnel_dead"] = 0 if ok else v.get("tunnel_dead", 0) + (ok is False)
                    if ok is False and (not p or p.poll() is not None or v["tunnel_dead"] >= 2):
                        if v["tunnel_dead"] >= 2:
                            out(f"  {v['name']}: its tunnel lives but carries nothing; opening it again")
                        retunnel(v, port, out)
                        v["tunnel_dead"] = 0
                except RemoteError as e:
                    out(f"  {v['name']}: {e}")
            line.append(f"{v['shard']}: {s['rows'] if s['rows'] is not None else s['status'].lower()}"
                        + (" done" if s["done"] else "" if s["alive"] else " stopped"))
        out(f"  {SS.now()[11:19]} rows by shard · " + " · ".join(line))
        finished = [s["done"] or (s["status"] == "RUNNING" and not s["alive"]) or v.get("starts", 1) >= 6
                    for v, s in zip(st["vms"], states)]
        if not keep and not all(finished):
            # a VM whose shard is done stops costing now, not when the slowest shard ends (its folder waits in the
            # bucket); the last ones go with the collection below
            done = [v for v, s_ in zip(st["vms"], states) if s_["done"] and not v.get("released")]
            def free(v):
                try:
                    v["rows"] = next(s_["rows"] for w, s_ in zip(st["vms"], states) if w is v)
                    release(v, benchmark, session, st["bucket"], out)
                except RemoteError as e:   # kept: collected with the rest at the end
                    out(f"  {v['name']}: not released yet ({e})")
            if done:
                with ThreadPoolExecutor(max_workers=len(done)) as pool_:
                    list(pool_.map(free, done))
                _save(st)
        if all(finished):
            for v, s in zip(st["vms"], states):
                if not s["done"]:
                    out(f"  shard {v['shard']} stopped without finishing:\n    " + s["log"].replace("\n", "\n    "))
            break
        time.sleep(POLL_S)
    for v in st["vms"]:
        untunnel(v)
    with tempfile.TemporaryDirectory() as d:
        with ThreadPoolExecutor(max_workers=len(st["vms"])) as pool_:
            dirs = list(pool_.map(lambda v: collect(v, benchmark, session, st["bucket"], d), st["vms"]))
        merge(benchmark, session, dirs, st["args"]["arms"])
    bench = specs.benchmark(benchmark)
    if (bench.get("judge") or {}).get("via") == "codex":   # judged here, after the run, through Codex
        from evals.adapters import judge_session
        judge_session(bench, session, out=out)
    st["state"], st["collected_at"] = "collected", SS.now()
    t0 = datetime.datetime.fromisoformat(st["started_at"])
    now = datetime.datetime.now(datetime.timezone.utc)
    st["vm_minutes"] = round(sum(((datetime.datetime.fromisoformat(v["released_at"]) if v.get("released_at") else now)
                                  - t0).total_seconds() / 60 for v in st["vms"]), 1)
    out(f"  collected {sum(1 for _ in R.load(benchmark, session))} rows from {len(st['vms'])} VMs "
        f"({st['vm_minutes']} VM-minutes of {st['machine']}, spot)")
    st["summary"] = report.show(benchmark, session, st["model_llm"], st["args"]["arms"], st["baseline"], st["size"], out=out)
    _save(st)
    if not keep:
        left = [v for v in st["vms"] if not v.get("released")]
        if left:
            delete(left, out)
        st["state"] = "collected; VMs deleted"
        _save(st)
    return st["summary"]


def status(benchmark, session, out=print):
    st = load(benchmark, session)
    out(f"{benchmark} · session {session} · {st['state']} · {len(st['vms'])} {st['machine']} VMs")
    for v in st["vms"]:
        s = shard_state(v, benchmark, session) if "deleted" not in st["state"] else {"status": "DELETED", "rows": None,
                                                                                      "alive": False, "log": ""}
        out(f"  shard {v['shard']} {v['name']} ({v['zone']}): {s['status'].lower()}, {s['rows']} rows"
            + (", running" if s["alive"] else ""))
    return st


def down(benchmark, session, out=print):
    st = load(benchmark, session)
    delete(st["vms"], out)
    st["state"] = st["state"] + "; VMs deleted"
    _save(st)
