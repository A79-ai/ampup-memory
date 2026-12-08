"""OpenViking learns from the practice runs AmpUp learned from: the `openviking-learned` arms' builds.

AmpUp's arms learn advice from Haiku's graded practice runs (APPLES.md 6). For the generic-memory column to see the
same train set, grader and outcome, OpenViking 0.4.23 is trained on exactly the records AmpUp's recorder posted
(`POST /runs`), with its own training framework (`openviking.session.train`):

- **The records.** Each practice run's record is made again by the advice folder's own `advice_runs.py payload()`,
  and its sha256 must equal the one the recorder logged in `runs/fold<k>.jsonl` when AmpUp recorded it (`records`).
  The goal and no-goal folders logged the same runs (tests/test_openviking_learned_tau2_lme.py).
- **A record as OpenViking's training types** (`rollout`):
  - `Case`: a stable name per benchmark task (a hash of its id, so no id is written), `task_signature` = the record's
    task (the opening AmpUp routes on), `input` = {domain, user_query: the same text}, and a generic `Rubric` that
    says what the benchmark's grader checks, with nothing task-specific (TAU2_RUBRIC, LME_RUBRIC);
  - `Rollout.messages`: the record's trace, line for line, as the speakers' turns (`turns`): joined back with
    newlines they are the record's trace exactly;
  - `Rollout.evaluation`: the grader's verdict, `RubricEvaluation(passed = reward > 0, score = reward, feedback =
    [the reason AmpUp got])`, with one criterion result carrying the same verdict and the record's outcome as its
    evidence. So task, trace, outcome, reward and reason are all there, and nothing else (`record_of` inverts it).
- **Folds, as AmpUp's.** τ²: fold k's account learns only the runs AmpUp's fold-k store recorded (the runs of tasks
  outside fold k: 400, 392, 392); LongMemEval: one account learns the 101 dev runs. Each fold is its own OpenViking
  account (`tau2-fold<k>`, `lme-dev`): OpenViking keeps an account's files under `/local/<account>/`, so one fold
  can't read another's.
- **Training** is OpenViking's batch-training path, `SessionCommitPolicyTrainer` (evals/builds/openviking_train_tau2_lme.py,
  run under OpenViking's own Python): one session per rollout, committed; the server distills experiences into
  `viking://user/<user>/memories/experiences` of the fold's account. Its model is OpenViking's configured one, Claude
  Haiku 5.5 through OpenRouter (AmpUp learns on Opus 5.5), every call metered through a pass-through.

The build is the row's pinned OpenViking workspace (its documents, never ingested again) plus the fold accounts,
archived with its sha256; `python -m evals build <bench>/openviking-learned` restores it like any OpenViking build.

    python3 -m evals.builds.openviking_learned_tau2_lme rollouts tau2 --out <dir>          # the records, as rollouts
    python3 -m evals.builds.openviking_learned_tau2_lme train tau2 --ws <ws> --dir <dir> [--folds 1,2,3] [--limit N] --spend
    python3 -m evals.builds.openviking_learned_tau2_lme finish tau2 --ws <ws> --out evals/builds/tau2-banking/learned --archive <dir>
    python3 -m evals.builds.openviking_learned_tau2_lme render tau2 --ws <the restored build's ws, or a copy>   # the served folder
    python3 -m evals.builds.openviking_learned_tau2_lme experiences --url <server> --account tau2-fold1 --user tau2

The arm serves the experiences as AmpUp's advice is served (`render`): each task's own fold's experiences, ranked by
OpenViking's `find` with the opening AmpUp routed on, the best whole ones within the median length of the row's
ampup-goal served advice, rendered once into a pinned folder beside `openviking`'s unchanged search.
"""
import argparse
import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import time
import urllib.request

from evals import results as R

ADVICE = {"tau2": os.path.join(R.ROOT, "evals", "advice", "tau2-banking"),
          "lme": os.path.join(R.ROOT, "evals", "advice", "longmemeval")}
# The folders whose recorders posted the runs (the goal and no-goal arms recorded the same ones)
RECORDED_BY = ("ampup-goal-1", "ampup-nogoal-1")
FOLDS = {"tau2": (1, 2, 3), "lme": (1,)}
# One OpenViking account per fold, and the user whose experiences it learns (viking://user/<user>/memories/...)
ACCOUNTS = {"tau2": {1: "tau2-fold1", 2: "tau2-fold2", 3: "tau2-fold3"}, "lme": {1: "lme-dev"}}
USERS = {"tau2": "tau2", "lme": "lme"}
TRAIN_SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "openviking_train_tau2_lme.py")
METER = os.path.join(R.ROOT, "orca-bench", "runs", "ampup-goal-1", "tools", "meter.py")

# What the benchmark's grader checks, said once for every case: no task-specific answer.
TAU2_RUBRIC = {
    "name": "tau2_banking_grader",
    "description": "τ²-bench banking's own grader. The conversation passes (reward +1) when the bank's database ends "
                   "exactly as the bank's policy requires for this customer's request and the expected account "
                   "actions were made with the arguments policy requires (by the agent, or by the customer through "
                   "tools the agent gives them); otherwise it fails (reward -1).",
    "criteria": [{"name": "accounts_end_as_policy_requires", "required": True, "weight": 1.0,
                  "description": "Every account change the bank's policy requires for the request is made, with the "
                                 "right arguments, and nothing policy doesn't call for is changed; the database "
                                 "check and the action checks both pass."}],
}
LME_RUBRIC = {
    "name": "longmemeval_answer_check",
    "description": "LongMemEval's own answer check. The answer passes (reward +1) when LongMemEval's judge finds it "
                   "matches the expected answer to the user's question about their past chat sessions; when the "
                   "history doesn't hold the answer, it passes only by saying so. Otherwise it fails (reward -1).",
    "criteria": [{"name": "answer_matches_expected", "required": True, "weight": 1.0,
                  "description": "The answer gives the expected fact, count, date, preference or update from the "
                                 "user's past sessions, or says the history doesn't hold it when it doesn't."}],
}
DOMAIN = {"tau2": "banking_knowledge", "lme": "longmemeval"}


def advice_module(bench, folder=RECORDED_BY[0]):
    """The advice folder's own advice_runs.py, which made the records AmpUp's recorder posted."""
    path = os.path.join(ADVICE[bench], folder, "advice_runs.py")
    spec = importlib.util.spec_from_file_location(f"advice_runs_{bench}_{folder.replace('-', '_')}", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def digest(run, reward):
    """The sha256 the recorder logged for a record (advice_runs.py record)."""
    return hashlib.sha256(json.dumps([run, reward], sort_keys=True).encode()).hexdigest()


def records(bench, fold, folder=RECORDED_BY[0]):
    """[(log entry, run, reward)] of the runs AmpUp's fold store recorded, each made again from its trace and checked
    against the sha256 its recorder logged."""
    mod = advice_module(bench, folder)
    traces = {"/".join(r[:4]): r[4] for r in mod.practice()}
    out = []
    with open(os.path.join(ADVICE[bench], folder, "runs", f"fold{fold}.jsonl")) as f:
        for line in f:
            e = json.loads(line)
            run, reward = mod.payload(json.load(open(traces[e["key"]])))
            if digest(run, reward) != e["sha256"]:
                raise SystemExit(f"{bench} fold {fold}: {e['key']} doesn't make the record its recorder logged")
            out.append((e, run, reward))
    return out


def turns(bench, run):
    """The record's task and trace as the conversation's turns: [{role, text}]. The task is the user's opening; each
    trace line is said by the customer (user) or the agent (assistant), consecutive lines of one speaker joined by
    newlines, so "\\n".join of the turns after the first is the trace exactly. LongMemEval's trace is the answerer's
    one record of the question (what it read and answered)."""
    out = [{"role": "user", "text": run["task"]}]
    if bench == "lme":
        return out + [{"role": "assistant", "text": run["trace"]}]
    for line in run["trace"].split("\n"):
        role = "user" if line.startswith("Customer") else "assistant"
        if len(out) > 1 and out[-1]["role"] == role:
            out[-1]["text"] += "\n" + line
        else:
            out.append({"role": role, "text": line})
    return out


def case_name(bench, task):
    """A stable case name per benchmark task, with no id in it: the practice runs of one task share their case."""
    return f"{'rho_bank' if bench == 'tau2' else 'lme_question'}_{hashlib.sha256(task.encode()).hexdigest()[:10]}"


def rollout(bench, fold, index, entry, run, reward):
    """One record as the JSON of an OpenViking Case, Rollout and RubricEvaluation (openviking_train_tau2_lme.py builds them)."""
    rubric = TAU2_RUBRIC if bench == "tau2" else LME_RUBRIC
    passed = reward["reward"] > 0
    verdict = {"criterion_name": rubric["criteria"][0]["name"], "passed": passed, "score": float(reward["reward"]),
               "feedback": [reward["reason"]], "evidence": [run["outcome"]]}
    return {
        "key": entry["key"],
        "case": {"name": case_name(bench, entry["task"]), "task_signature": run["task"],
                 "input": {"domain": DOMAIN[bench], "user_query": run["task"], "data_split": f"fold{fold}-train",
                           "task_no": index},
                 "rubric": rubric, "metadata": {}},
        "messages": turns(bench, run),
        "evaluation": {"passed": passed, "score": float(reward["reward"]), "feedback": [reward["reason"]],
                       "criterion_results": [verdict], "metadata": {"grader": rubric["name"]}},
        "metadata": {"task_no": index, "data_split": f"fold{fold}"},
        "sha256": entry["sha256"],
    }


def record_of(r):
    """The record a rollout carries, as AmpUp's recorder posted it: (run, reward)."""
    v = r["evaluation"]
    run = {"task": r["case"]["task_signature"], "trace": "\n".join(m["text"] for m in r["messages"][1:]),
           "outcome": v["criterion_results"][0]["evidence"][0]}
    return run, {"reward": int(v["score"]), "reason": v["feedback"][0]}


def rollouts(bench, fold):
    """The fold's rollouts, in the order AmpUp's recorder posted them; each checked to carry exactly its record."""
    out = []
    for i, (e, run, reward) in enumerate(records(bench, fold)):
        r = rollout(bench, fold, i, e, run, reward)
        if digest(*record_of(r)) != e["sha256"]:
            raise SystemExit(f"{e['key']}: the rollout doesn't carry its record exactly")
        if r["messages"][0]["text"] != run["task"]:
            raise SystemExit(f"{e['key']}: the rollout's opening isn't the record's task")
        out.append(r)
    return out


def write_rollouts(bench, out_dir, folds=None):
    os.makedirs(out_dir, exist_ok=True)
    paths = {}
    for k in folds or FOLDS[bench]:
        p = os.path.join(out_dir, f"rollouts-{bench}-fold{k}.jsonl")
        rows = rollouts(bench, k)
        with open(p, "w") as f:
            for r in rows:
                f.write(json.dumps(r, ensure_ascii=False, sort_keys=True) + "\n")
        paths[k] = p
        print(f"{bench} fold {k}: {len(rows)} rollouts -> {p}", file=sys.stderr)
    return paths


# --- the server it trains on -----------------------------------------------------------------------------------


def openviking_python():
    """OpenViking's own Python (its uv tool), next to openviking-server."""
    from evals.builds import openviking
    py = os.path.join(os.path.dirname(os.path.realpath(openviking.server_binary())), "python")
    if not os.path.exists(py):
        raise SystemExit(f"no Python beside {openviking.server_binary()}")
    return py


def train_config(ws, port, meter_url, key, spec):
    """The training server's config: the build's embedding and Haiku 5.5, both through the metering pass-through to
    OpenRouter; Agent Evolution on, so a session commit learns."""
    e = spec["openviking"]["embedding"]
    return {"server": {"host": "127.0.0.1", "port": port, "auth_mode": "dev",
                       "agent_evolution": {"enabled": True}},
            "storage": {"workspace": ws},
            "embedding": {"dense": {"provider": "openai", "model": e["model"], "api_base": meter_url,
                                    "api_key": key, "dimension": e["dimension"]}},
            "vlm": {"provider": "litellm", "model": spec["openviking"]["vlm"]["model"], "api_base": meter_url,
                    "api_key": key, "max_retries": 2}}


class TrainServer:
    """openviking-server over a workspace for training, and the meter its model calls go through. Its config holds
    the key, so it stays in `dir` with mode 600."""

    def __init__(self, spec, ws, dir_, port, meter_port, key):
        from evals.builds import openviking
        os.makedirs(dir_, exist_ok=True)
        self.usage = os.path.join(dir_, "usage.jsonl")
        self.meter = subprocess.Popen([sys.executable, METER, str(meter_port), self.usage],
                                      stdout=subprocess.DEVNULL, stderr=open(os.path.join(dir_, "meter.log"), "a"),
                                      start_new_session=True)
        conf = os.path.join(dir_, "ov.conf")
        fd = os.open(conf, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        os.write(fd, json.dumps(train_config(ws, port, f"http://127.0.0.1:{meter_port}/api/v1", key, spec)).encode())
        os.close(fd)
        self.log = open(os.path.join(dir_, "server.log"), "a")
        self.proc = subprocess.Popen([openviking.server_binary(), "--config", conf], stdout=self.log,
                                     stderr=self.log, start_new_session=True)
        self.url = f"http://127.0.0.1:{port}"
        t0 = time.time()
        while True:
            try:
                urllib.request.urlopen(self.url + "/health", timeout=2)
                break
            except OSError:
                if self.proc.poll() is not None or time.time() - t0 > 300:
                    self.close()
                    raise SystemExit(f"openviking-server didn't come up; see {self.log.name}")
                time.sleep(1)

    def close(self):
        for p in (self.proc, self.meter):
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=60)
                except subprocess.TimeoutExpired:
                    p.kill()
        self.log.close()


def call(url, path, account=None, user=None, body=None, timeout=120):
    h = {"Content-Type": "application/json"}
    if account:
        h["X-OpenViking-Account"] = account
    if user:
        h["X-OpenViking-User"] = user
    req = urllib.request.Request(url.rstrip("/") + path, method="POST" if body is not None else "GET",
                                 data=json.dumps(body).encode() if body is not None else None, headers=h)
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def experiences(url, account, user):
    """{name: text} of the experiences an account's user has learned."""
    root = f"viking://user/{user}/memories/experiences"
    q = urllib.request.quote(root, safe="")
    try:
        got = call(url, f"/api/v1/fs/ls?uri={q}&limit=10000", account, user)
    except urllib.error.HTTPError:
        return {}
    out = {}
    for e in got.get("result") or []:
        name = e["uri"].rstrip("/").rsplit("/", 1)[-1]
        if e.get("isDir") or not name.endswith(".md") or name.startswith("."):
            continue
        r = call(url, f"/api/v1/content/read?uri={urllib.request.quote(e['uri'], safe='')}", account, user)
        out[name] = r.get("result") if isinstance(r.get("result"), str) else json.dumps(r.get("result"))
    return out


def usage(path, since=0):
    """(calls, tokens in, tokens out, USD) the meter logged at or after `since` (a time), by model."""
    by = {}
    if os.path.exists(path):
        for line in open(path):
            u = json.loads(line)
            if u["t"] < since:
                continue
            m = by.setdefault(u.get("model") or "?", {"calls": 0, "in": 0, "out": 0, "usd": 0.0, "errors": 0})
            m["calls"] += 1
            m["in"] += u.get("in") or 0
            m["out"] += u.get("out") or 0
            m["usd"] += u.get("cost") or 0
            m["errors"] += u.get("status") != 200
    return by


def train(a):
    """Train each fold's account on its rollouts, the folds side by side on one server, every model call metered;
    stops every fold if the meter passes --cap-usd."""
    from evals import builds
    from evals.builds import openviking
    spec = builds.spec(f"{'tau2-banking' if a.bench == 'tau2' else 'longmemeval'}/openviking-learned")
    if spec.get("workspace_archive") and not a.spend:
        raise SystemExit(f"{spec['ref']} is built and archived already ({spec['workspace_archive']['sha256'][:12]}): "
                         "restore it with `python -m evals build`; --spend pays to train it again")
    if not a.spend:
        raise SystemExit("training calls Claude Haiku 5.5 through OpenRouter: add --spend")
    key = openviking.key()
    folds = [int(k) for k in a.folds.split(",")] if a.folds else list(FOLDS[a.bench])
    paths = write_rollouts(a.bench, os.path.join(a.dir, "rollouts"), folds)
    srv = TrainServer(spec, a.ws, os.path.join(a.dir, "server"), a.port, a.meter_port, key)
    t0, procs = time.time(), {}
    env = {k: v for k, v in os.environ.items() if k != "OPENROUTER_API_KEY"}   # the driver calls only the server
    try:
        for k in folds:
            src = paths[k]
            if a.limit:
                lim = os.path.join(a.dir, "rollouts", f"rollouts-{a.bench}-fold{k}-first{a.limit}.jsonl")
                with open(src) as f, open(lim, "w") as g:
                    g.writelines(f.readlines()[: a.limit])
                src = lim
            acct = a.account or ACCOUNTS[a.bench][k]
            cmd = [openviking_python(), "-I", TRAIN_SCRIPT,   # -I: its folder (this one, with openviking.py) off the path
                   "--url", srv.url, "--account", acct, "--user", USERS[a.bench], "--rollouts", src,
                   "--out", os.path.join(a.dir, f"commits-{acct}.jsonl"), "--run-id", acct,
                   "--concurrency", str(a.concurrency), "--chunk", str(a.chunk), "--retries", str(a.retries)]
            procs[acct] = subprocess.Popen(cmd, env=env, stdout=open(os.path.join(a.dir, f"train-{acct}.log"), "a"),
                                           stderr=subprocess.STDOUT)
            print(f"{acct}: training on {src}", file=sys.stderr, flush=True)
        while any(p.poll() is None for p in procs.values()):
            time.sleep(30)
            spent = sum(m["usd"] for m in usage(srv.usage, t0).values())
            if spent > a.cap_usd:
                for p in procs.values():
                    p.terminate()
                raise SystemExit(f"stopped: the meter passed ${a.cap_usd} (${spent:.2f}); the commits so far are "
                                 f"in {a.dir}, and a rerun resumes them")
        bad = {acct: p.returncode for acct, p in procs.items() if p.returncode}
        if bad:
            raise SystemExit(f"training exited with {bad}; see {a.dir}/train-<account>.log")
        for acct in procs:
            print(f"{acct}: {len(experiences(srv.url, acct, USERS[a.bench]))} experiences", file=sys.stderr)
        conf = os.path.join(a.dir, "server", "ovcli.conf")
        with open(conf, "w") as f:
            json.dump({"url": srv.url, "timeout": 3600}, f)
        subprocess.run(["ov", "wait", "--timeout", "3600"], env={**env, "OPENVIKING_CLI_CONFIG_FILE": conf})
    finally:
        for p in procs.values():
            if p.poll() is None:
                p.terminate()
        srv.close()
    got = usage(srv.usage, t0)
    print(json.dumps({"usage": got, "usd": round(sum(m["usd"] for m in got.values()), 4),
                      "seconds": round(time.time() - t0)}, indent=1))


def archive(ws, out):
    """The workspace as <out>/ws-<sha256[:8]>.tar.gz, rooted at ws/: entries sorted and owned by 0, so the same
    workspace gives the same tar; the import staging area (temp/upload) is left out, as the row's own builds did.
    Returns (path, sha256, bytes)."""
    import tarfile
    os.makedirs(out, exist_ok=True)
    tmp = os.path.join(out, "ws.tar.gz.part")

    def walk(root):
        for d, subdirs, files in os.walk(root):
            subdirs.sort()
            rel = os.path.relpath(d, root)
            yield rel
            for f in sorted(files):
                r = os.path.normpath(os.path.join(rel, f))
                if r.startswith(os.path.join("temp", "upload") + os.sep) or f.startswith("._") or f == ".DS_Store":
                    continue
                yield r

    def clean(ti):
        ti.uid = ti.gid = 0
        ti.uname = ti.gname = ""
        return ti

    with tarfile.open(tmp, "w:gz", compresslevel=6, format=tarfile.PAX_FORMAT) as t:
        for rel in walk(ws):
            t.add(os.path.join(ws, rel), arcname=os.path.normpath(os.path.join("ws", rel)), recursive=False,
                  filter=clean)
    h = hashlib.sha256()
    with open(tmp, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    final = os.path.join(out, f"ws-{h.hexdigest()[:8]}.tar.gz")
    os.replace(tmp, final)
    return final, h.hexdigest(), os.path.getsize(final)


def export(url, bench, out):
    """Each fold account's experiences as they are served, to <out>/<account>/<name>.md: what the arm can show."""
    counts = {}
    for k, acct in ACCOUNTS[bench].items():
        d = os.path.join(out, acct)
        shutil.rmtree(d, ignore_errors=True)
        os.makedirs(d)
        exps = experiences(url, acct, USERS[bench])
        for name, text in exps.items():
            with open(os.path.join(d, name), "w") as f:
                f.write(strip_meta(text) + "\n")
        counts[k] = len(exps)
    return counts


def strip_meta(text):
    """An experience's text as the arm shows it: without OpenViking's MEMORY_FIELDS comment (links and version)."""
    import re
    return re.sub(r"\n*<!-- MEMORY_FIELDS.*?-->\s*", "\n", text or "", flags=re.S).strip()


# --- serving: each task's experiences, pre-rendered where AmpUp's advice goes ---------------------------------------

BENCH = {"tau2": "tau2-banking", "lme": "longmemeval"}
# The row's ampup-goal served advice: its median length over the mini is how much of the experiences a task is shown
AMPUP_SERVED = {"tau2": "evals/advice/tau2-banking/ampup-goal-1/served-repaired",
                "lme": "evals/advice/longmemeval/ampup-goal-1/served-repaired"}
# What `budget()` measured (2026-10-21), in characters: τ² 9,927.5 over the mini's 74 served files (9,149 over all
# 97), LongMemEval 35,509 over its 120. The tests check it still does.
BUDGET = {"tau2": 9928, "lme": 35509}
SERVED = {"tau2": "evals/builds/tau2-banking/learned/served", "lme": "evals/builds/longmemeval/learned/served"}
SCAN = {"tau2": "python3 -m evals.builds.openviking_learned_tau2_lme render tau2: in each task's served file, evals/advice/"
                "leak_scan.py's identity and value strings of that task (customer name, emails, phones, account and "
                "card numbers, expected actions' ids, amounts and free text) and its id; a hit is replaced by […] in "
                "that file alone",
        "lme": "python3 -m evals.builds.openviking_learned_tau2_lme render lme: in each question's served file, its expected "
               "answer as AmpUp's scan checks it (advice_runs.py leaks: a short answer as whole words, a long one by "
               "any run of 6 of its words) and its id; a number (advice_runs.NUMBER) is left, anything else replaced "
               "by […] in that file alone, as AmpUp's scan does (evals/advice/longmemeval/ampup-goal-1/leaks.json)"}
TITLE = {"tau2": "Experience learned from practice conversations: ",
         "lme": "Experience learned from practice questions: "}


def budget(bench):
    """The median character length of the row's ampup-goal served advice (each file stripped) over the mini's tasks,
    rounded to a whole character."""
    import statistics
    from evals import specs
    b = specs.benchmark(BENCH[bench])
    folder = os.path.join(R.ROOT, AMPUP_SERVED[bench])
    lens = [len(open(os.path.join(folder, f"{t}.md")).read().strip())
            for t in specs.tasks(b, specs.size(b, "mini")["split"])]
    return int(round(statistics.median(lens)))


def scored_tasks(bench):
    """{task: fold} of every task the arm can be scored on, as AmpUp's served folder has one file per: τ²'s 97 tasks
    by fold (evals/splits/tau2-banking/folds.json), LongMemEval's 120 mini questions (its one dev-trained account)."""
    if bench == "tau2":
        folds = json.load(open(os.path.join(R.ROOT, "evals", "splits", "tau2-banking", "folds.json")))["folds"]
        return {t: int(k) for k, ts in folds.items() for t in ts}
    mini = os.path.join(R.ROOT, "evals", "splits", "longmemeval", "mini.txt")
    return {t.strip(): 1 for t in open(mini) if t.strip()}


def pick(bench, ranked, texts, limit):
    """A task's served text: its experiences best first, each whole and headed as one, while the text stays within
    `limit` characters (the first that would pass it, and every one after, left out). `ranked` is [(name, score)]."""
    text, shown = "", []
    for name, score in ranked:
        block = f"## {TITLE[bench]}{name}\n\n{texts[name]}"
        cand = f"{text}\n\n{block}" if text else block
        if len(cand) > limit:
            break
        text = cand
        shown.append([name, round(score, 4), len(block)])
    return text, shown


def _leak_hits(bench, task, text):
    """What of a task's own answer its served text holds: τ², leak_scan.py's identity and value strings and the task id;
    LongMemEval, the AmpUp scan's answer check (advice_runs.leaks) and the question id."""
    if bench == "tau2":
        sys.path.insert(0, os.path.join(R.ROOT, "evals", "advice"))
        import leak_scan
        return sorted(x for x in leak_scan.tau2_strings(task) | {task} if x in text)
    return advice_module("lme").leaks(task, text) + ([task] if task in text else [])


def redact(bench, task, text, hit):
    """`text` with a leaked `hit` replaced by […], as the AmpUp scan redacts (advice_runs.py scan); (text, count)."""
    import re
    if bench == "lme" and hit != task:
        from evals.adapters import longmemeval as L
        gold = str(L.questions()[task]["answer"]).strip()
        new, n = re.subn(r"(?<![A-Za-z0-9])" + re.escape(gold) + r"(?![A-Za-z0-9])", "[…]", text, flags=re.I)
        if n:
            return new, n
        words = [re.escape(w) for w in hit.split()]
        return re.subn(r"(?<![A-Za-z0-9])" + r"[^A-Za-z0-9]+".join(words) + r"(?![A-Za-z0-9])", "[…]", text,
                       flags=re.I)
    return text.replace(hit, "[…]"), text.count(hit)


def render(a):
    """Each scored task's experiences, as the arm shows them where AmpUp's advice goes, from the learned workspace
    served read-only: OpenViking's own `find` over the task's fold account's experiences, queried with the opening
    AmpUp routed the task on (advice_runs.question), every experience ranked; the best, whole, within the budget
    (BUDGET, the median length of the row's ampup-goal served advice). Then the leak scan, as AmpUp's: in each task's
    file, its own answer's strings; a number word or numeral in LongMemEval is left (advice_runs.NUMBER), anything else
    replaced by […] in that file alone. Writes <served>/<task>.md, and served.json and leaks.json beside the folder."""
    from evals import builds
    from evals.builds import openviking
    bench = a.bench
    limit = budget(bench)
    if limit != BUDGET[bench]:
        raise SystemExit(f"the ampup-goal served advice's median is now {limit}, not the {BUDGET[bench]} recorded")
    spec = builds.spec(f"{BENCH[bench]}/openviking-learned")
    served = os.path.join(R.ROOT, SERVED[bench])
    mod = advice_module(bench)
    number = getattr(advice_module("lme"), "NUMBER")
    shutil.rmtree(served, ignore_errors=True)
    os.makedirs(served)
    index, scan = {}, {"numbers_left": {}, "redacted": {}, "left": {}}
    srv = openviking.Server(spec, a.ws, a.port)
    try:
        texts = {}
        for k, acct in ACCOUNTS[bench].items():
            texts[k] = {n[:-3]: strip_meta(t) for n, t in experiences(srv.url, acct, USERS[bench]).items()}
        root = f"viking://user/{USERS[bench]}/memories/experiences/"
        for task, k in sorted(scored_tasks(bench).items()):
            acct, query = ACCOUNTS[bench][k], mod.question(task)
            got = call(srv.url, "/api/v1/search/find", acct, USERS[bench],
                       {"query": query, "target_uri": root.rstrip("/"), "limit": len(texts[k]) + 10})
            ranked, seen = [], set()
            for h in (got.get("result") or {}).get("memories") or []:
                uri = h.get("uri", "")
                name = uri[len(root):].split("/", 1)[0].removesuffix(".md") if uri.startswith(root) else None
                if name in texts[k] and name not in seen:
                    seen.add(name)
                    ranked.append((name, float(h.get("score") or 0.0)))
            ranked.sort(key=lambda x: (-x[1], x[0]))
            text, shown = pick(bench, ranked, texts[k], limit)
            if not shown:
                text = mod.NO_ADVICE
            for hit in _leak_hits(bench, task, text):
                if bench == "lme" and number.match(hit):
                    scan["numbers_left"][task] = hit
                    continue
                text, n = redact(bench, task, text, hit)
                if n:
                    scan["redacted"].setdefault(task, []).append({"string": hit, "occurrences": n})
                else:
                    scan["left"].setdefault(task, []).append(hit)
            with open(os.path.join(served, f"{task}.md"), "w") as f:
                f.write(text.rstrip() + "\n")
            index[task] = {"fold": k, "account": acct, "query_sha256": hashlib.sha256(query.encode()).hexdigest(),
                           "ranked": len(ranked), "experiences": len(texts[k]), "chars": len(text.rstrip()),
                           "shown": shown}
    finally:
        srv.close()
    base = os.path.dirname(served)
    with open(os.path.join(base, "served.json"), "w") as f:
        json.dump({"budget_chars": limit, "budget_from": AMPUP_SERVED[bench], "build": spec["ref"],
                   "archive_sha256": (spec.get("workspace_archive") or {}).get("sha256"), "tasks": index},
                  f, indent=1, sort_keys=True)
        f.write("\n")
    with open(os.path.join(base, "leaks.json"), "w") as f:
        json.dump({**scan, "scan": SCAN[bench]}, f, indent=1, sort_keys=True)
        f.write("\n")
    from evals import specs
    print(json.dumps({"served": len(index), "budget": limit, "sha256": specs.content_hash(SERVED[bench]),
                      "leaks": scan}, indent=1))
    return 1 if scan["left"] else 0


def finish(a):
    """After training: archive the workspace as training left it (sha256, for the spec to pin), then serve it and export
    what each fold account holds (`render` makes and leak-scans what each task is shown)."""
    from evals import builds
    from evals.builds import openviking
    spec = builds.spec(f"{'tau2-banking' if a.bench == 'tau2' else 'longmemeval'}/openviking-learned")
    if a.archive:
        path, sha, size = archive(a.ws, a.archive)
        print(json.dumps({"archive": path, "sha256": sha, "bytes": size}), flush=True)
    srv = openviking.Server(spec, a.ws, a.port)
    try:
        counts = export(srv.url, a.bench, a.out)
        docs = srv.count(spec["openviking"]["collection"])
    finally:
        srv.close()
    print(json.dumps({"experiences": counts, "documents": docs}, indent=1))


def main():
    ap = argparse.ArgumentParser(prog="python -m evals.builds.openviking_learned_tau2_lme")
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("rollouts")
    r.add_argument("bench", choices=sorted(FOLDS))
    r.add_argument("--out", required=True)
    t = sub.add_parser("train")
    t.add_argument("bench", choices=sorted(FOLDS))
    t.add_argument("--ws", required=True, help="a copy of the row's restored OpenViking workspace, trained in place")
    t.add_argument("--dir", required=True, help="rollouts, commits, server config and meter log")
    t.add_argument("--folds")
    t.add_argument("--account", help="train into this account instead of the fold's (a smoke)")
    t.add_argument("--limit", type=int, help="only the first N rollouts of each fold (a smoke)")
    t.add_argument("--port", type=int, default=9600)
    t.add_argument("--meter-port", type=int, default=9601)
    t.add_argument("--concurrency", type=int, default=8, help="commits at once, per fold")
    t.add_argument("--chunk", type=int, default=32, help="rollouts handed to OpenViking's trainer at once, per fold")
    t.add_argument("--retries", type=int, default=3, help="retries of a failed commit, with fresh session ids")
    t.add_argument("--cap-usd", type=float, default=38.0, help="stop every fold once the meter passes this")
    t.add_argument("--spend", action="store_true")
    f = sub.add_parser("finish")
    f.add_argument("bench", choices=sorted(FOLDS))
    f.add_argument("--ws", required=True)
    f.add_argument("--out", required=True, help="where each account's experiences are exported")
    f.add_argument("--port", type=int, default=9607)
    f.add_argument("--archive", help="archive the workspace into this folder")
    s = sub.add_parser("render")
    s.add_argument("bench", choices=sorted(FOLDS))
    s.add_argument("--ws", required=True, help="the learned build's restored workspace, or a copy of it")
    s.add_argument("--port", type=int, default=9608)
    e = sub.add_parser("experiences")
    e.add_argument("--url", required=True)
    e.add_argument("--account", required=True)
    e.add_argument("--user", required=True)
    a = ap.parse_args()
    if a.cmd == "rollouts":
        write_rollouts(a.bench, a.out)
    elif a.cmd == "train":
        train(a)
    elif a.cmd == "finish":
        finish(a)
    elif a.cmd == "render":
        sys.exit(render(a))
    else:
        for name, text in sorted(experiences(a.url, a.account, a.user).items()):
            print(f"## {name}\n{text}\n")


if __name__ == "__main__":
    main()
