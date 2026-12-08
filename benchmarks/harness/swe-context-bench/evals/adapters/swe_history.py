"""SWE-ContextBench's historical tasks, attempted and graded: the practice runs the AmpUp arms' advice learns from.

The 1,006 historical tasks (swe-context-bench/data/full/history_ids.txt) are none of the 357 targets. Two adapters:

- `swe-context-practice` (SWEPractice): **the practice runs** (the evaluation protocol: advice is learned from Haiku
  5.5's own runs without AmpUp memory). The scored harness exactly (evals/adapters/swe_context.py: the same Codex
  0.161.0, prompt, 900 s, 2 CPUs and 6 GB, OpenRouter through evals/or_proxy.py with Haiku's prompt caching), arm
  `none`, in each task's official SWE-bench image reset to the published base commit, as the recorded historical
  attempts ran (swe-context-bench/scripts/generate_history.py).
- `swe-context-history` (SWEHistory): the recorded GPT-6 Luna attempts (results/swe-context-history/full-v5) graded
  again, a reference only. No agent runs and no model is called.

Both grade with `Grader`: the official SWE-bench harness (swebench, in its own Python: `harness.python`) in the task's
official image (`swebench/sweb.eval.x86_64.<id>`), with the task as the official dataset defines it at a pinned
revision (`harness.datasets`: SWE-bench for the 706 Python tasks, SWE-bench_Multilingual for the 300 others; each file
checked by its sha256). Resolved means every FAIL_TO_PASS test passes and no PASS_TO_PASS test breaks.

Outcomes, as the harness gives them:
- an empty patch is unresolved, with no container (`No patch`);
- a patch that doesn't apply, or tests past the time limit, are unresolved (`Patch failed`, `Tests timed out`);
- anything else that leaves no report (an image pull, Docker), or a report the harness flags as an environment
  failure, is an infrastructure failure (InfraError): retried, then reported failed, never unresolved.
Each task's image is removed once it is graded, so a VM's disk holds only its workers' images.
"""
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.request
import uuid
from pathlib import Path

from evals import results as R
from evals.adapters import Adapter, InfraError
from evals.adapters.swe_context import SWEContext

ARM = "recorded"
CACHE = Path(R.ROOT)/"swe-context-bench"/".cache"/"history-grading"
HISTORY = Path(R.ROOT)/"swe-context-bench"/"data"/"full"/"history_tasks.jsonl"
NAME = "gpt-6-luna-history"           # the recorded predictions' model_name_or_path: a folder of the harness's logs
APPLY_FAIL = ">>>>> Patch Apply Failed"   # swebench.harness.constants.APPLY_PATCH_FAIL
TIMED_OUT = "Test timed out after"        # swebench's EvaluationError for tests past --timeout
RATE_LIMIT = ("toomanyrequests", "rate limit")


def _sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def _cmd(args, **kw):
    return subprocess.run(args, capture_output=True, text=True, **kw)


# Run by the harness's Python (it has pyarrow): the named tasks' official rows, from the pinned parquet files, as JSONL.
ROWS = r"""
import json, sys, pyarrow.parquet as pq
want = set(open(sys.argv[1]).read().split())
out = open(sys.argv[2], "w")
for src in sys.argv[3:]:
    name, path = src.split("=", 1)
    for r in pq.read_table(path).to_pylist():
        if r["instance_id"] in want:
            r["_dataset"] = name
            out.write(json.dumps(r, default=list) + "\n")
"""


def outcome(task, logs, stdout="", stderr=""):
    """The grade of one harness run from what it left in `logs` (its log folder for the task): {resolved, error,
    report, tests_status}; raises InfraError when it says nothing about the patch."""
    rep = logs/"report.json"
    if rep.exists():
        r = json.loads(rep.read_text())[task]
        if r.get("infra_failure"):
            raise InfraError(f"SWE-bench harness: environment failure ({r.get('infra_failure_reason')}) on {task}")
        return {"resolved": bool(r.get("resolved")), "error": None, "report": R.rel(rep),
                "patch_applied": r.get("patch_successfully_applied"), "tests_status": r.get("tests_status")}
    log = (logs/"run_instance.log").read_text(errors="replace") if (logs/"run_instance.log").exists() else ""
    if APPLY_FAIL in log:
        return {"resolved": False, "error": "Patch failed", "report": None, "patch_applied": False}
    if TIMED_OUT in log:
        return {"resolved": False, "error": "Tests timed out", "report": None, "patch_applied": True}
    said = (log or stderr or stdout)[-600:]
    if any(s in said.lower() for s in RATE_LIMIT):
        raise InfraError(f"Docker Hub rate limit pulling {task}'s image: {said[-200:]}", kind="image_pull",
                         retry_after=900)
    raise InfraError(f"SWE-bench harness left no report for {task}: {said}")


class Grader:
    """The official SWE-bench harness for the historical tasks: the pinned datasets, swebench's Python, and one
    harness run per patch (`grade`)."""

    def __init__(self, bench):
        h = bench["harness"]
        self.python = h.get("python") or sys.executable
        self.version = str(h["swebench"])
        self.timeout = int(h.get("grader_timeout_s", 1800))   # the harness's default limit on a task's tests
        self.datasets = h["datasets"]
        self.instances = {}

    def check(self):
        """The swebench version in its Python, or SystemExit."""
        r = _cmd([self.python, "-c", "import importlib.metadata as m; print(m.version('swebench'))"])
        have = r.stdout.strip()
        if have != self.version:
            raise SystemExit(f"swebench {self.version} is needed in {self.python}, found "
                             f"{have or r.stderr.strip()[-200:]} (evals/remote/setup-swe-history.sh)")
        return have

    def _datasets(self):
        """{name: local parquet path}, each downloaded once and checked by its sha256."""
        CACHE.mkdir(parents=True, exist_ok=True)
        out = {}
        for d in self.datasets:
            p = CACHE/f"{d['sha256']}.parquet"
            if not (p.exists() and _sha(p) == d["sha256"]):
                tmp = p.with_suffix(".part")
                with urllib.request.urlopen(d["url"], timeout=600) as r, open(tmp, "wb") as f:
                    shutil.copyfileobj(r, f)
                if _sha(tmp) != d["sha256"]:
                    raise SystemExit(f"{d['url']} isn't the file the spec pins (sha256 {d['sha256'][:12]})")
                os.replace(tmp, p)
            out[d["name"]] = p
        return out

    def load_instances(self, tasks):
        files = self._datasets()
        key = hashlib.sha256(json.dumps([sorted(tasks), sorted(d["sha256"] for d in self.datasets)]).encode()).hexdigest()
        rows = CACHE/f"instances-{key[:16]}.jsonl"
        if not rows.exists():
            ids = CACHE/f"ids-{key[:16]}.txt"
            ids.write_text("\n".join(sorted(tasks)) + "\n")
            r = _cmd([self.python, "-c", ROWS, str(ids), str(rows) + ".part",
                      *[f"{n}={p}" for n, p in files.items()]])
            if r.returncode:
                raise SystemExit(f"couldn't read the official datasets with {self.python}: {r.stderr[-800:]}")
            os.replace(str(rows) + ".part", rows)
        self.instances = {r["instance_id"]: r for r in map(json.loads, rows.read_text().splitlines())}
        missing = sorted(set(tasks) - set(self.instances))
        if missing:
            raise SystemExit(f"{len(missing)} historical tasks aren't in the pinned datasets: {missing[:5]}")
        return rows

    def pins(self, rows):
        return {"swebench": self.version, "python": self.python, "grader_timeout_s": self.timeout,
                "datasets": [{k: d[k] for k in ("name", "url", "sha256")} for d in self.datasets],
                "instances_sha256": _sha(rows)}

    def grade(self, task, patch, d, name):
        """{resolved, error, report, patch_applied, tests_status} for `patch` on `task`, its harness files under
        d/swebench; an empty patch is unresolved without a container."""
        if not patch.strip():
            return {"resolved": False, "error": "No patch", "report": None, "patch_applied": None}
        inst = self.instances[task]
        tag = "h" + uuid.uuid4().hex[:10]
        work = d/"swebench"
        shutil.rmtree(work, ignore_errors=True)
        work.mkdir()
        (work/"instance.jsonl").write_text(json.dumps({k: v for k, v in inst.items() if k != "_dataset"},
                                                      default=list) + "\n")
        (work/"prediction.jsonl").write_text(json.dumps({"instance_id": task, "model_name_or_path": name,
                                                         "model_patch": patch}) + "\n")
        # no key of any kind: the harness calls no model
        env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": os.environ.get("HOME", "/tmp"), "LANG": "C.UTF-8"}
        try:
            r = _cmd([self.python, "-m", "swebench.harness.run_evaluation", "--dataset_name", "instance.jsonl",
                      "--predictions_path", "prediction.jsonl", "--instance_ids", task, "--max_workers", "1",
                      "--run_id", tag, "--timeout", str(self.timeout), "--report_dir", "."],
                     cwd=work, env=env, timeout=self.timeout + 3600)
        finally:
            for c in _cmd(["docker", "ps", "-aq", "--filter", f"name=sweb.eval.{task.lower()}.{tag}"]).stdout.split():
                _cmd(["docker", "rm", "-f", c])
            if inst.get("image"):   # each image serves one task: freed as soon as it is graded
                _cmd(["docker", "image", "rm", "-f", inst["image"]])
        (work/"stdout.txt").write_text(r.stdout)
        (work/"stderr.txt").write_text(r.stderr)
        return outcome(task, work/"logs"/"run_evaluation"/tag/name.replace("/", "__")/task, r.stdout, r.stderr)


def _grade_once(grader, task, patch, d, name):
    """A task's grade, from d/grader.json when a resumed run graded it already: never graded twice."""
    if (d/"grader.json").exists():
        return json.loads((d/"grader.json").read_text())
    t0 = time.time()
    g = grader.grade(task, patch, d, name)
    g["grader_s"] = round(time.time() - t0, 2)
    (d/"grader.json").write_text(json.dumps(g, indent=1) + "\n")
    return g


class SWEHistory(Adapter):
    """The recorded GPT-6 Luna attempts, graded again (a reference: not the advice's practice runs)."""

    def __init__(self, bench, session_dir):
        super().__init__(bench, session_dir)
        self.recorded = Path(R.ROOT)/bench["harness"]["recorded"]
        self.grader = Grader(bench)
        self.attempts = {}

    # the grader's state, as the tests and callers name it
    python = property(lambda self: self.grader.python, lambda self, v: setattr(self.grader, "python", v))
    instances = property(lambda self: self.grader.instances, lambda self, v: setattr(self.grader, "instances", v))

    def load_instances(self, tasks):
        return self.grader.load_instances(tasks)

    def load_attempts(self):
        """task -> {prediction, agent}: each recorded attempt's patch and agent record, from the packed traces,
        checked against the archive's recorded sha256."""
        index = json.loads((self.recorded/"traces.archive.json").read_text())
        tar = self.recorded/index["archive"]
        if _sha(tar) != index["archive_sha256"]:
            raise SystemExit(f"{R.rel(tar)} isn't the archive {R.rel(self.recorded)}/traces.archive.json records")
        out = {}
        with tarfile.open(tar) as t:
            for m in t:
                parts = m.name.split("/")
                if len(parts) == 5 and parts[:3] == ["traces", "none", "run0"] and parts[4] in ("prediction.json",
                                                                                                    "agent.json"):
                    body = json.load(t.extractfile(m))
                    out.setdefault(parts[3], {})[parts[4][:-5]] = body[parts[3]] if parts[4] == "prediction.json" else body
        self.attempts = out
        return index

    def preflight(self, arms, model, customer):
        if [a["name"] for a in arms] != [ARM] or any(a.get("memory") for a in arms):
            raise SystemExit(f"{self.bench['name']} grades the recorded attempts alone: --arms {ARM}")
        if not model.get("recorded"):
            raise SystemExit(f"{self.bench['name']} runs no agent: name the recorded attempts' model (gpt6-luna)")
        if _cmd(["docker", "info"]).returncode:
            raise SystemExit("Docker must be running")
        self.grader.check()
        from evals import specs
        tasks = specs.tasks(self.bench)
        index = self.load_attempts()
        rows = self.load_instances(tasks)
        if set(tasks) - set(self.attempts):
            raise SystemExit(f"tasks without a recorded attempt: {sorted(set(tasks) - set(self.attempts))[:5]}")
        return {**self.grader.pins(rows), "recorded": {"path": R.rel(self.recorded), **index},
                "docker": _cmd(["docker", "version", "--format", "{{.Server.Version}}"]).stdout.strip()}

    def describe(self, task, arm, model, customer, run):
        return f"{task} · the recorded attempt, graded by the SWE-bench harness in its official image (no model call)"

    def run_task(self, task, arm, model, customer, run):
        try:
            return self._grade(task, run)
        except (subprocess.TimeoutExpired, OSError, json.JSONDecodeError) as exc:
            raise InfraError(f"{type(exc).__name__}: {str(exc)[:300]}") from exc

    def _grade(self, task, run):
        d = Path(self.session_dir)/"traces"/ARM/f"run{run}"/task
        d.mkdir(parents=True, exist_ok=True)
        att, inst = self.attempts[task], self.instances[task]
        patch = att["prediction"].get("model_patch") or ""
        (d/"patch.diff").write_text(patch)
        grade = _grade_once(self.grader, task, patch, d, NAME)
        agent, usage = att["agent"], att["agent"].get("usage") or {}
        return {"attrs": {"repo": inst["repo"], "dataset": inst.get("_dataset"), "image": inst.get("image"),
                          "patch_applied": grade.get("patch_applied")},
                "metrics": {"resolved": float(bool(grade["resolved"]))},
                "grader": {"kind": f"SWE-bench harness (swebench {self.grader.version}) in the task's official image; "
                                   "FAIL_TO_PASS + PASS_TO_PASS",
                           "report": R.rel(d/"grader.json")},
                "tokens_in": usage.get("input_tokens"), "tokens_out": usage.get("output_tokens"),
                "cost_usd": 0.0,   # grading calls no model; the attempt was paid for when it was recorded
                "steps": agent.get("steps"), "latency_s": grade["grader_s"],
                # the recorded trajectory, packed: `python swe-context-bench/scripts/trace_store.py restore <recorded>`
                "trace": f"{R.rel(self.recorded)}/traces/none/run0/{task}/trajectory.jsonl",
                "error": grade.get("error") or ("agent time budget exhausted" if agent.get("timed_out") else None),
                "setup": {"harness": "Codex", "version": "0.161.0", "recorded": True, "reasoning_effort": "medium",
                          "agent_returncode": agent.get("returncode"), "timed_out": agent.get("timed_out"),
                          "memory": False, "grader_s": grade["grader_s"]}}


class SWEPractice(SWEContext):
    """Haiku's practice runs on the historical tasks: the scored SWE harness (Codex through evals/or_proxy.py), in each
    task's official image reset to its published base, graded by `Grader`. No memory arm runs here."""

    def __init__(self, bench, session_dir):
        Adapter.__init__(self, bench, session_dir)
        self.data_dir = Path(R.ROOT)/bench["harness"].get("data_dir", "swe-context-bench/data/full")
        self.case_dir = None   # the targets' upstream cases: never read here
        self.tasks = {r["instance_id"]: r for r in map(json.loads, HISTORY.read_text().splitlines())}
        from evals.adapters.swe_context import BASE
        self.binary_dir = BASE/".cache/codex/package/vendor/x86_64-unknown-linux-musl"
        self.grader = Grader(bench)

    def preflight(self, arms, model, customer):
        if any(a.get("memory") for a in arms):
            raise SystemExit(f"{self.bench['name']} is the advice's practice runs: no arm with memory (the evaluation protocol)")
        from evals import specs
        targets = set((Path(R.ROOT)/"swe-context-bench/data/full/full_ids.txt").read_text().split())
        if targets & set(self.tasks):
            raise SystemExit("a target among the practice tasks")
        pins = super().preflight(arms, model, customer)
        self.grader.check()
        rows = self.grader.load_instances(specs.tasks(self.bench))
        return {**pins, "grader": self.grader.pins(rows), "image_template": self.bench["harness"]["image_template"],
                "reset_to_base": bool(self.bench["harness"].get("reset_to_base"))}

    def describe(self, task, arm, model, customer, run):
        return super().describe(task, arm, model, customer, run).replace(
            "official test grader", "graded by the SWE-bench harness")

    def graded_fields(self, task, arm, prediction, directory, agent):
        # A grader retry/resume reuses the exact saved prediction, never a fresh solver attempt.
        if agent.get("service_error"):
            raise InfraError(f"Codex service failure (partial prediction preserved): {agent['service_error']}")
        try:
            grade = _grade_once(self.grader, task, prediction.get("model_patch") or "", directory,
                                prediction.get("model_name_or_path") or "agent")
        finally:
            _cmd(["docker", "image", "rm", "-f", self.image(task)])   # the solver's image, the grader's too
        inst = self.grader.instances[task]
        return {"attrs": {"repo": inst["repo"], "dataset": inst.get("_dataset"), "image": agent["image_id"],
                          "patch_applied": grade.get("patch_applied")},
                "metrics": {"resolved": float(bool(grade["resolved"]))},
                "grader": {"kind": f"SWE-bench harness (swebench {self.grader.version}) in the task's official image; "
                                   "FAIL_TO_PASS + PASS_TO_PASS",
                           "report": R.rel(directory/"grader.json")},
                "tokens_in": agent["usage"].get("input_tokens"), "tokens_out": agent["usage"].get("output_tokens"),
                "cost_usd": agent["cost_usd"], "steps": agent["steps"],
                "latency_s": round(agent["solver_s"] + grade["grader_s"], 2),
                "trace": R.rel(directory/"trajectory.jsonl"),
                "error": "agent time budget exhausted" if agent["timed_out"] else grade.get("error"),
                "setup": {"harness": "Codex", "version": "0.161.0",
                          "reasoning_effort": agent.get("reasoning_effort", "medium"),
                          **{k: agent[k] for k in ("provider", "agent", "cost_basis") if k in agent},
                          "agent_returncode": agent["returncode"], "timed_out": agent["timed_out"], "memory": False,
                          "solver_s": round(agent["solver_s"], 2), "grader_s": grade["grader_s"]}}
