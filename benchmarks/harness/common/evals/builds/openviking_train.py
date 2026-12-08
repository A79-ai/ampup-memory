#!/usr/bin/env python3
"""Train an OpenViking workspace on AmpUp's practice runs with OpenViking's own trainer (the `openviking-learned` arms).

Runs under OpenViking's own Python (it imports openviking 0.4.23's session/train package):

    env -i HOME=$HOME PATH=$PATH ~/.local/share/uv/tools/openviking/bin/python \
      evals/builds/openviking_train.py --key-file ~/ampup/or.key --bench orca-bench --records <records.jsonl> --base <ws archive> --out <dir> \
      [--users orca-fold1,orca-fold2] [--limit N] [--port 9650] [--meter 9651] [--concurrency 8] [--max-usd 40] \
      [--no-base] [--vlm-base http://127.0.0.1:<shim port>/api/v1] [--vlm-model openrouter/anthropic/claude-opus-5.5]

`--no-base` starts from a new, empty workspace instead of a document index, for a benchmark with no documents
(ALFWorld): OpenViking then holds only what its trainer learns. `--vlm-base` sends the VLM's calls to another
OpenAI-compatible endpoint, such as evals/claude_shim.py, which answers them with `claude -p` on the Claude Code
subscription under the same model name; embeddings still go through the meter to OpenRouter, so the meter's log then
holds the embedding calls only and the shim's log the VLM's.

1. Unpacks the row's pinned OpenViking build (`--base`, its archive: the documents' index, paid for once) into
   <out>/ws. The documents are not ingested again.
2. Starts openviking-server 0.4.23 on it, 127.0.0.1:<port>, auth `dev` (the account and user come from each request's
   X-OpenViking-Account/User headers), with Agent Evolution on and every model call through a metering pass-through to
   OpenRouter (tools/meter.py logs each call's tokens and OpenRouter's charge): the VLM is Claude Haiku 5.5 (litellm,
   `openrouter/anthropic/claude-haiku-5.5`) and embeddings are text-embedding-3-small, as the index was made.
3. For each record (evals/builds/openviking_learned.py: exactly what AmpUp's recorder posted for one practice run), one
   rollout, trained with OpenViking's `SessionCommitPolicyTrainer`, the trainer its own batch train/eval runner uses
   (session/train/batch_runner.py):
   - Case: name = the task id; task_signature = the task text AmpUp routed on (code fences written ~~~: fence_safe);
     a rubric saying what the benchmark's
     grader checks (openviking_learned.RUBRICS), with no task's answer;
   - Rollout messages: the task (user), the condensed trace AmpUp recorded (assistant) and the outcome (assistant);
   - evaluation: the grader's verdict, passed = reward > 0, score = reward, feedback = [the grader's reason], one
     criterion result with the same.
   The trainer writes each rollout to a session (its CaseSpec message first, the OutcomeEvaluation message last) and
   commits it with the memory types cases, trajectories and experiences; the server's compressor extracts the
   trajectory and distils experiences into viking://user/<user>/memories/experiences. Each user is trained only on its
   own records (one user per fold), as the account of the request.
4. Waits for OpenViking's queue to drain, lists each user's experiences, saves the model usage, stops the server and
   archives <out>/ws as <out>/ws-<sha8>.tar.gz (root `ws/`): the build's archive.

It stops (and reports) before the metered spend passes --max-usd. A paid build is made once: it refuses when the spec
(evals/builds/<bench>/openviking-learned.yaml) pins a trained workspace already (`--spend` to pay again; a `--limit`
smoke is allowed), and when <out> exists (`--resume` continues one that stopped, skipping the records whose commit
completed).
"""
import argparse
import asyncio
import hashlib
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
METER = os.path.join(ROOT, "orca-bench", "runs", "ampup-goal-1", "tools", "meter.py")
OPENROUTER = "https://openrouter.ai/api/v1"
VLM = "openrouter/anthropic/claude-haiku-5.5"
EMBED = {"provider": "openai", "model": "openai/text-embedding-3-small", "dimension": 1536}
# this folder holds evals/builds/openviking.py, which would shadow the openviking package: import from the repo root
sys.path = [p for p in sys.path if os.path.abspath(p or ".") != HERE]
sys.path.insert(0, ROOT)
from evals.builds.openviking_learned import RUBRICS  # noqa: E402  (plain Python, no repo dependency)

POLICY_SNAPSHOT = "ampup-practice-runs"   # the rollouts were run without any OpenViking memory


def _sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def spent(usage):
    if not os.path.exists(usage):
        return 0.0, 0
    rows = [json.loads(l) for l in open(usage) if l.strip()]
    return sum(r.get("cost") or 0 for r in rows), len(rows)


def fence_safe(text):
    """The CaseSpec goes to the server as JSON in a ```json fence, which OpenViking's parser cuts at the first ``` it
    meets (compressor_v3._JSON_FENCE_RE is non-greedy), so a task holding a code fence would end the JSON early (592 of
    SWE's 1,006 issues do). In the case's task_signature, a fence is written ~~~, Markdown's other fence; the task's
    own message, which the trajectory is extracted from, keeps the text exactly."""
    return text.replace("```", "~~~")


def rollout(bench, rec, index):
    from openviking.message import Message, TextPart
    from openviking.session.train import (Case, CriterionResult, Rollout, Rubric, RubricCriterion,
                                          RubricEvaluation)
    rb = RUBRICS[bench]
    crit, desc = rb["criterion"]
    case = Case(name=rec["id"], task_signature=fence_safe(rec["task"]),
                input={"task_id": rec["id"], "data_split": rec["user"], "task_no": index},
                rubric=Rubric(name=rb["name"], description=rb["description"],
                              criteria=[RubricCriterion(name=crit, description=desc, required=True, weight=1.0)]),
                metadata={"benchmark": bench, "fold": rec["fold"]})

    def msg(role, text):
        return Message(id=uuid.uuid4().hex, role=role, parts=[TextPart(text=text)])

    passed = rec["reward"] > 0
    evaluation = RubricEvaluation(
        passed=passed, score=float(rec["reward"]),
        criterion_results=[CriterionResult(criterion_name=crit, passed=passed, score=float(rec["reward"]),
                                           feedback=[rec["reason"]], evidence=[])],
        feedback=[rec["reason"]], metadata={"grader": bench})
    return Rollout(case=case, messages=[msg("user", rec["task"]), msg("assistant", rec["trace"]),
                                        msg("assistant", rec["outcome"])],
                   policy_snapshot_id=POLICY_SNAPSHOT, evaluation=evaluation,
                   metadata={"data_split": rec["user"], "task_no": index, "task_id": rec["id"]})


def _get(url, path, user=None):
    req = urllib.request.Request(url + path, headers={"X-OpenViking-Account": "default",
                                                      **({"X-OpenViking-User": user} if user else {})})
    with urllib.request.urlopen(req, timeout=120) as r:
        return json.load(r)


def queue_busy(url):
    table = (_get(url, "/api/v1/observer/queue").get("result") or {}).get("status") or ""
    for line in table.splitlines():
        cells = [c.strip() for c in line.strip("|").split("|")]
        if cells and cells[0] == "TOTAL":
            pending, progress = int(cells[1]), int(cells[2])
            return (pending, progress) if pending or progress else None
    return None


def experiences(url, user):
    uri = f"viking://user/{user}/memories/experiences"
    try:
        got = _get(url, f"/api/v1/fs/ls?uri={urllib.request.quote(uri, safe='')}&limit=10000", user)
    except Exception:
        return []
    return sorted(e["uri"] for e in got.get("result") or [] if str(e.get("uri", "")).endswith(".md")
                  and not e["uri"].rsplit("/", 1)[-1].startswith("."))


async def _commit(trainer, policy, url, bench, user, part, done_log, a, usage, total):
    """Commit one chunk of (index, record); returns the ones whose commit failed."""
    usd, calls = spent(usage)
    if usd > a.max_usd:
        raise SystemExit(f"stopped: ${usd:.2f} metered over {calls} calls passes --max-usd {a.max_usd}")
    t0 = time.time()
    res = await trainer.train_rollouts([rollout(bench, r, j) for j, r in part], policy)
    results = res.apply_result.metadata.get("commit_results") or []
    if len(results) != len(part):
        raise SystemExit(f"{user}: {len(part)} rollouts sent, {len(results)} commit results")
    failed = []
    with open(done_log, "a") as f:
        for (j, r), c in zip(part, results):
            f.write(json.dumps({"id": r["id"], "user": user, "index": j, "status": c.get("task_status"),
                                "error": c.get("error"), "session_id": c.get("session_id"),
                                "s": round(time.time() - t0, 1)}) + "\n")
            if c.get("error"):
                failed.append((j, r))
    usd, calls = spent(usage)
    with open(done_log) as f:
        ok = len({d["id"] for d in map(json.loads, f) if d["user"] == user and not d.get("error")})
    print(f"{user}: {ok}/{total} committed ({len(failed)} failed in this chunk), ${usd:.3f} over {calls} model "
          f"calls, {len(experiences(url, user))} experiences", flush=True)
    return failed


async def train_user(url, bench, user, recs, done_log, a, usage):
    from openviking.session.train import ExperienceSet, SessionCommitPolicyTrainer
    from openviking_cli.client.http import AsyncHTTPClient
    client = AsyncHTTPClient(url=url, account="default", user=user, timeout=3600.0)
    await client.initialize()
    try:
        trainer = SessionCommitPolicyTrainer(client=client, run_id=f"{user}-{int(time.time())}",
                                             commit_concurrency=a.concurrency, timeout_seconds=3600)
        policy = ExperienceSet(root_uri=f"viking://user/{user}/memories/experiences", policies=[])
        chunk = max(a.concurrency * 2, 1)
        # The first commit alone: a new user's space is made on its first write, and concurrent first writes race
        # for its lock (OpenViking answers the losers with a 500). Failed commits are retried once at the end.
        parts = [recs[:1]] + [recs[i:i + chunk] for i in range(1, len(recs), chunk)]
        failed = []
        for part in [p for p in parts if p]:
            failed += await _commit(trainer, policy, url, bench, user, part, done_log, a, usage, len(recs))
        if failed:
            print(f"{user}: retrying {len(failed)} failed commits", flush=True)
            trainer = SessionCommitPolicyTrainer(client=client, run_id=f"{user}-retry-{int(time.time())}",
                                                 commit_concurrency=a.concurrency, timeout_seconds=3600)
            await _commit(trainer, policy, url, bench, user, failed, done_log, a, usage, len(recs))
    finally:
        await client.close()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bench", required=True, choices=sorted(RUBRICS))
    ap.add_argument("--records", required=True)
    ap.add_argument("--base", help="the row's pinned OpenViking build archive (root ws/)")
    ap.add_argument("--base-sha256", help="its sha256, as its spec pins it")
    ap.add_argument("--no-base", action="store_true", help="start from an empty workspace (a benchmark with no documents)")
    ap.add_argument("--vlm-model", default=VLM,
                    help="the trainer's model, as litellm names it (default Haiku 5.5; openrouter/anthropic/claude-opus-5.5 "
                         "learns with the model memstore's advice is learned with)")
    ap.add_argument("--vlm-base", help="send the VLM's calls here (an OpenAI-compatible /api/v1, e.g. evals/claude_shim.py) "
                                       "instead of through the meter to OpenRouter")
    ap.add_argument("--out", required=True)
    ap.add_argument("--users", help="train only these users (comma-separated)")
    ap.add_argument("--limit", type=int, help="the first N records of each user only (a smoke)")
    ap.add_argument("--port", type=int, default=9650)
    ap.add_argument("--meter", type=int, default=9651)
    ap.add_argument("--concurrency", type=int, default=8)
    ap.add_argument("--max-usd", type=float, default=40.0)
    ap.add_argument("--resume", action="store_true")
    ap.add_argument("--spend", action="store_true", help="train again although the spec pins a trained workspace")
    ap.add_argument("--no-archive", action="store_true")
    ap.add_argument("--key-file", help="a file holding the OpenRouter key: a .env line or the bare key (else OPENROUTER_API_KEY)")
    a = ap.parse_args()
    if a.no_base == bool(a.base or a.base_sha256) or (a.base and not a.base_sha256):
        raise SystemExit("give --base and --base-sha256, or --no-base")
    key = os.environ.get("OPENROUTER_API_KEY")
    if a.key_file:   # a .env line, or the bare key (~/ampup/or.key)
        from evals import keys
        text = open(a.key_file).read()
        key = keys.value(text) or (text.strip() if len(text.strip().split()) == 1 and "=" not in text else None)
    if not key:
        raise SystemExit("OpenViking calls OpenRouter: set OPENROUTER_API_KEY (or --key-file)")
    spec = os.path.join(ROOT, "evals", "builds", a.bench, "openviking-learned.yaml")
    if os.path.exists(spec) and "workspace_archive:" in open(spec).read() and not a.spend and not a.limit:
        # the paid-build guard: this build is made and pinned (evals/builds/README.md: paid builds are paid for once)
        raise SystemExit(f"{os.path.relpath(spec, ROOT)} pins a trained workspace already: `python -m evals build "
                         f"{a.bench}/openviking-learned` restores it; --spend trains (and pays) again")
    out = os.path.abspath(a.out)
    ws = os.path.join(out, "ws")
    if os.path.exists(out) and not a.resume:
        raise SystemExit(f"{out} exists: a paid build is made once (--resume continues one that stopped)")
    if not os.path.isdir(ws):
        os.makedirs(out, exist_ok=True)
        if a.no_base:   # no documents: OpenViking makes the workspace on start
            os.makedirs(ws)
        else:
            if _sha(a.base) != a.base_sha256:
                raise SystemExit(f"{a.base} isn't the pinned base build")
            with tarfile.open(a.base) as t:
                t.extractall(out, filter="data")
    recs = [json.loads(l) for l in open(a.records) if l.strip()]
    users = a.users.split(",") if a.users else sorted({r["user"] for r in recs})
    done_log = os.path.join(out, "commits.jsonl")
    done = {(d["user"], d["id"]) for d in map(json.loads, open(done_log)) if not d.get("error")} \
        if os.path.exists(done_log) else set()
    plan = {}
    for u in users:
        mine = [(i, r) for i, r in enumerate(x for x in recs if x["user"] == u)]
        if a.limit:
            mine = mine[:a.limit]
        plan[u] = [(i, r) for i, r in mine if (u, r["id"]) not in done]
    usage = os.path.join(out, "usage.jsonl")
    meter = subprocess.Popen([sys.executable, METER, str(a.meter), usage], stdout=subprocess.DEVNULL,
                             stderr=open(os.path.join(out, "meter.log"), "a"), start_new_session=True)
    via = f"http://127.0.0.1:{a.meter}/api/v1"
    conf = {"server": {"host": "127.0.0.1", "port": a.port, "auth_mode": "dev", "agent_evolution": {"enabled": True}},
            "agent_evolution": {"enabled": True},
            # the server takes 8 session commits at a time by default; let it take as many as the trainer sends
            "queue_workers": {"session_commit": {"max_concurrent": max(8, a.concurrency * len(users))}},
            "storage": {"workspace": ws},
            "embedding": {"dense": {**EMBED, "api_base": via, "api_key": key}},
            "vlm": {"provider": "litellm", "model": a.vlm_model, "api_key": "shim" if a.vlm_base else key, "max_retries": 3,
                    "api_base": a.vlm_base or via}}
    priv = tempfile.mkdtemp(prefix="ov-train-")
    path = os.path.join(priv, "ov.conf")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    os.write(fd, json.dumps(conf).encode())
    os.close(fd)
    cli = os.path.join(priv, "ovcli.conf")
    with open(cli, "w") as f:
        json.dump({"url": f"http://127.0.0.1:{a.port}", "timeout": 3600}, f)
    os.environ["OPENVIKING_CLI_CONFIG_FILE"] = cli
    env = {"HOME": os.environ.get("HOME", "/tmp"), "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
           "LANG": "en_US.UTF-8"}
    log = open(os.path.join(out, "server.log"), "a")
    srv = subprocess.Popen([os.path.join(os.path.dirname(sys.executable), "openviking-server"), "--config", path],
                           stdout=log, stderr=log, env=env, start_new_session=True)
    url = f"http://127.0.0.1:{a.port}"
    t0 = time.time()
    try:
        for _ in range(300):
            try:
                urllib.request.urlopen(url + "/health", timeout=2)
                break
            except OSError:
                if srv.poll() is not None:
                    raise SystemExit(f"openviking-server exited: {out}/server.log")
                time.sleep(1)
        os.remove(path)   # the server has read its config (it holds the key)
        for u in users:
            print(f"{u}: {len(plan[u])} rollouts to train", flush=True)

        async def every_user():   # the users (folds) train side by side, each in its own space
            await asyncio.gather(*[train_user(url, a.bench, u, plan[u], done_log, a, usage) for u in users if plan[u]])

        asyncio.run(every_user())
        idle = 0
        while idle < 3:
            time.sleep(10)
            idle = 0 if queue_busy(url) else idle + 1
        got = {u: experiences(url, u) for u in users}
        with open(os.path.join(out, "experiences.json"), "w") as f:
            json.dump(got, f, indent=1)
        try:
            with open(os.path.join(out, "observer-models.json"), "w") as f:
                json.dump(_get(url, "/api/v1/observer/models"), f, indent=1)
        except Exception as e:   # the usage audit is a cross-check only; the meter is the record
            print(f"observer/models: {e}", flush=True)
    finally:
        srv.terminate()
        try:
            srv.wait(timeout=60)
        except subprocess.TimeoutExpired:
            srv.kill()
        meter.terminate()
        log.close()
        if os.path.exists(path):
            os.remove(path)
    usd, calls = spent(usage)
    rows = [json.loads(l) for l in open(usage)] if os.path.exists(usage) else []
    commits = [json.loads(l) for l in open(done_log)] if os.path.exists(done_log) else []
    trained = {(c["user"], c["id"]) for c in commits if not c.get("error")}
    wanted = {(u, r["id"]) for u, part in plan.items() for _, r in part} | done
    summary = {"bench": a.bench, "base": None if a.no_base else a.base_sha256, "vlm_via": a.vlm_base or "openrouter",
               "vlm_model": a.vlm_model,
               "records": {u: len([r for r in recs if r["user"] == u]) for u in users},
               "limit": a.limit, "trained": {u: sum(1 for x in trained if x[0] == u) for u in users},
               "not_trained": sorted(f"{u}/{i}" for u, i in wanted - trained),
               "commit_attempts_failed": sum(1 for c in commits if c.get("error")),
               "commit_errors": sorted({str(c.get("error"))[:120] for c in commits if c.get("error")}),
               "experiences": {u: len(v) for u, v in got.items()}, "seconds": round(time.time() - t0),
               "model_calls": {"calls": calls, "usd": round(usd, 4),
                               "tokens_in": sum(r.get("in") or 0 for r in rows),
                               "tokens_out": sum(r.get("out") or 0 for r in rows),
                               "failed": sum(r.get("status") != 200 for r in rows),
                               "by_model": {m: round(sum(r.get("cost") or 0 for r in rows if r.get("model") == m), 4)
                                            for m in sorted({str(r.get("model")) for r in rows})}}}
    if not a.no_archive:
        tmp = os.path.join(out, "ws.tar.gz")
        with tarfile.open(tmp, "w:gz") as t:
            t.add(ws, arcname="ws")
        sha = _sha(tmp)
        final = os.path.join(out, f"ws-{sha[:8]}.tar.gz")
        os.rename(tmp, final)
        summary.update(archive=final, sha256=sha, bytes=os.path.getsize(final))
    with open(os.path.join(out, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
    print(json.dumps(summary, indent=1))


if __name__ == "__main__":
    main()
