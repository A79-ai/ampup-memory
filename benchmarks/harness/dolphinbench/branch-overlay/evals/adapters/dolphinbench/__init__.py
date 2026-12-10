"""DolphinBench (mem0, dolphinbench.ai): an assistant's memory graded by the actions it takes for one user.

Three personas, each about 500k tokens of dated user messages over five years (13,539 messages in all), and 600
tests, 200 per persona: a request that needs something the history established (a recipient, a channel, a
date, a value, how to word it), done through simulated email, Slack, calendar, CRM and other apps, and graded
on the app calls the agent makes. See README.md here for how this adapter runs it and how that differs from
DolphinBench's own protocol.

The harness is Codex CLI on the ChatGPT sign-in (codex.py): one isolated `codex exec` per test, with the test's
own app state on DolphinBench's MCP app server, prepared and graded by DolphinBench's own code (db_helper.py,
run in the checkout's venv). The judge is the grader's own: GPT-5.6 Sol at medium reasoning, served by Codex
through judge_shim.py.

    python3 -m evals.adapters.dolphinbench fetch                 # the pinned release, its venv, the test cache
    python3 -m evals.adapters.dolphinbench split --check         # the mini and smoke task lists
    python3 -m evals.adapters.dolphinbench corpus <dir>          # the history as memstore episodes
    python -m evals run dolphinbench --arms none,files --model gpt56-luna-codex --tasks smoke
"""
import atexit
import datetime as dt
import hashlib
import json
import os
import random
import re
import shutil
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

import yaml

from evals import results as R
from evals import specs
from evals.adapters import Adapter, InfraError
from evals.adapters.dolphinbench import claude, codex, judge_shim, lean, ov_memory

HERE = os.path.dirname(os.path.abspath(__file__))
DATA = os.path.join(R.ROOT, "data", "dolphinbench")
RELEASE = os.path.join(DATA, "release")
PYTHON = os.path.join(DATA, ".venv", "bin", "python")
HELPER = os.path.join(HERE, "db_helper.py")
PERSONAS = {"morgan": "Morgan Chen", "alex": "Alex Valdez", "riley": "Riley Tanaka"}
MINI_PER_PERSONA, MINI_SEED = 30, 20261020
# GPT-5.6 Luna's API list price (DolphinBench pricing/latest.json), for the cost these runs would have had on
# the API; Codex on the ChatGPT sign-in costs nothing per call.
LUNA_USD = {"input": 0.20e-6, "cached": 0.02e-6, "output": 1.20e-6}


def bench_spec():
    return specs.benchmark("dolphinbench")


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def fetch(bench=None):
    """Clone DolphinBench at the pinned commit, check its manifest, make its venv and the per-test cache."""
    d = (bench or bench_spec())["dataset"]
    if not os.path.isdir(os.path.join(RELEASE, ".git")):
        os.makedirs(DATA, exist_ok=True)
        subprocess.run(["git", "clone", "-q", d["repo"], RELEASE], check=True)
    head = subprocess.run(["git", "-C", RELEASE, "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    if head != d["commit"]:
        subprocess.run(["git", "-C", RELEASE, "fetch", "-q", "origin"], check=True)
        subprocess.run(["git", "-C", RELEASE, "checkout", "-q", d["commit"]], check=True)
    if sha256(os.path.join(RELEASE, "manifest.json")) != d["manifest_sha256"]:
        raise SystemExit(f"{RELEASE}/manifest.json doesn't match the sha256 the benchmark spec pins")
    if not os.path.exists(PYTHON):
        subprocess.run(["uv", "venv", "-q", "--python", "3.11", os.path.dirname(os.path.dirname(PYTHON))], check=True)
        subprocess.run(["uv", "pip", "install", "-q", "--python", PYTHON, "-r",
                        os.path.join(RELEASE, "requirements.txt")], check=True)
    helper("cache")  # checks every released file against the manifest, as DolphinBench's runner does
    return RELEASE


def helper(cmd, *args, env=None):
    r = subprocess.run([PYTHON, HELPER, "--release", RELEASE, cmd, *map(str, args)], capture_output=True,
                       text=True, env={**os.environ, **(env or {})})
    if r.returncode:
        raise InfraError(f"db_helper {cmd} {' '.join(map(str, args))}: {(r.stderr or r.stdout).strip()[-600:]}")
    return json.loads(r.stdout)


# --- tasks ---------------------------------------------------------------------------------------------------

def task_id(persona, n):
    return f"{persona}-{int(n):03d}"


def parse_task(task):
    persona, n = task.rsplit("-", 1)
    return persona, n


def all_tasks():
    return [task_id(p, i) for p in PERSONAS for i in range(1, 201)]


def mini():
    """30 tests per persona, drawn once with a fixed seed: 90 in all."""
    rng = random.Random(MINI_SEED)
    return sorted(t for p in PERSONAS for t in rng.sample([task_id(p, i) for i in range(1, 201)], MINI_PER_PERSONA))


SPLITS = {"mini": mini, "smoke": lambda: [task_id(p, 1) for p in PERSONAS], "all": all_tasks}


def split_path(name):
    return os.path.join(R.ROOT, "evals", "splits", "dolphinbench", f"{name}.txt")


# --- the history ---------------------------------------------------------------------------------------------

def history(persona):
    """The persona's released history: (message id, narrative date, text), in order."""
    with open(os.path.join(RELEASE, "registry", "personas", persona, "life_sim.yaml")) as f:
        sessions = yaml.safe_load(f)["sessions"]
    return [(s["id"], s["narrative_date"], s["messages"][0].strip()) for s in sessions]


def corpus(out, personas=None, limit=None):
    """The history as memstore episodes: one per message, dated, in its persona's own team scope.

    An episode's body is the message as the agent would be sent it (`[<date>] <text>`), its source
    `note:dolphinbench/<persona>/<message id>` (memstore reads notes as running text), its id the body's sha256.
    `limit` keeps each persona's first messages only (a pilot)."""
    os.makedirs(out, exist_ok=True)
    n = 0
    with open(os.path.join(out, "episodes.jsonl"), "w") as f:
        for p in personas or PERSONAS:
            for sid, date, text in history(p)[:limit]:
                body = f"[{date}] {text}"
                when = dt.datetime.fromisoformat(date)
                f.write(json.dumps({"episode_id": hashlib.sha256(f"{p}\n{body}".encode()).hexdigest(),
                                    "source": f"note:dolphinbench/{p}/{sid}",
                                    "occurred_at": int(when.timestamp() * 1_000_000), "scope": f"team:{p}",
                                    "acl": ["*"], "body": body}, ensure_ascii=False) + "\n")
                n += 1
    return n


def history_files(persona):
    """The files arm's folder: the persona's history as one markdown file per month, each message under its
    date and id. Made once per checkout, outside every run's working folder, then copied into it."""
    d = os.path.join(DATA, "history", persona)
    if os.path.isdir(d) and os.listdir(d):
        return d
    tmp = d + ".tmp"
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    months = {}
    for sid, date, text in history(persona):
        months.setdefault(date[:7], []).append(f"## {date} (message {sid})\n\n{text}\n")
    for month, parts in months.items():
        with open(os.path.join(tmp, f"{month}.md"), "w") as f:
            f.write(f"# {PERSONAS[persona]}: messages from {month}\n\n" + "\n".join(parts))
    os.replace(tmp, d)
    return d


# --- the run -------------------------------------------------------------------------------------------------

def soul(persona):
    """DolphinBench's assistant identity (harness/benchmark_soul.md), without its Hermes name."""
    with open(os.path.join(RELEASE, "harness", "benchmark_soul.md")) as f:
        text = f.read().replace("{{persona_name}}", PERSONAS[persona])
    text = re.sub(r"You are Hermes Agent, a\s+direct", "You are a direct", text)
    return re.sub(r"\s*\n\s*", " ", text.split("\n", 2)[-1]).strip()


def instructions(persona, date, arm):
    lines = [soul(persona),
             # Codex tells the model the machine's date; the request's own date is "today" in the benchmark.
             f"Today's date is {date}."]
    memory = (arm.get("serve") or {}).get("instructions")
    if memory:
        lines.append(memory.format(name=PERSONAS[persona]))
    return "\n\n".join(lines)


def harness(model):
    """The agent's harness: Claude Code for a model whose entry says `harness: claude`, else Codex."""
    return claude if model.get("harness") == "claude" else codex


def list_usd(usage):
    cached = usage.get("cached_input_tokens", 0)
    return round((usage.get("input_tokens", 0) - cached) * LUNA_USD["input"] + cached * LUNA_USD["cached"]
                 + usage.get("output_tokens", 0) * LUNA_USD["output"], 6)


def calls_of(events):
    """The agent's tool calls, in order, as the trace keeps them."""
    out = []
    for ev in events:
        it = ev.get("item") or {}
        if ev.get("type") != "item.completed":
            continue
        if it.get("type") == "mcp_tool_call":
            res = it.get("result") or {}
            text = "".join(c.get("text", "") for c in res.get("content") or [] if isinstance(c, dict))
            out.append({"server": it.get("server"), "tool": it.get("tool"), "arguments": it.get("arguments"),
                        "result": text[:20000], "error": it.get("error")})
        elif it.get("type") == "command_execution":
            out.append({"server": "shell", "tool": "command", "arguments": {"command": it.get("command")},
                        "result": (it.get("aggregated_output") or "")[:20000], "exit_code": it.get("exit_code")})
    return out


# Where a run's shell may read: its own folder. Anything naming the benchmark's data, a results folder or a
# path outside the run's folder is an isolation breach, and the row says so. HARNESS_ROOT: this checkout.
HARNESS_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
BREACH = re.compile(r"dolphinbench|facts\.yaml|life_sim|/tests/|" + re.escape(HARNESS_ROOT)
                    + r"|\.\./|~/|/Users/|/private/|/tmp/|/var/")


def breaches(calls, cwd):
    out = []
    for c in calls:
        if c["server"] != "shell":
            continue
        cmd = c["arguments"]["command"]
        cmd_s = " ".join(cmd) if isinstance(cmd, list) else str(cmd)
        for d in (os.path.realpath(cwd), cwd):
            cmd_s = cmd_s.replace(d, ".")
        if BREACH.search(cmd_s):
            out.append(cmd_s[:300])
    return out


# --- memstore -------------------------------------------------------------------------------------------------

# What memstore's Claude Code plugin adds on a session's first prompt (the ampup-memory repo's src/hook.rs: `prompt`,
# `advise`, `recall`), so a memory arm starts as an agent with the plugin would.
RECALL_K = 8
ADVICE_LEAD = "Advice from the team memory (memstore), learned from past sessions like this one"
# The OpenViking arms' advice (openviking-learned's pinned experiences) goes where a memstore arm's note goes, under
# the same lead with the memory's own name (the arm's serve.advice_lead).
OV_ADVICE_LEAD = "Advice from your memory (OpenViking), learned from past sessions like this one"
RECALL_LEAD = "From the team memory (memstore)"


class Servers:
    """One `memstore serve --workspaces` per distinct serve environment (an arm's `serve.env`), against the
    catalog the MEMSTORE_* environment names (a local one: the ampup-memory repo's tools/dev/env.sh). Extraction
    and compiling are off; reads are pinned to a snapshot, which memstore serves read-only."""

    def __init__(self, log_dir):
        self.log_dir, self.up = log_dir, {}

    def url(self, env):
        key = json.dumps(env, sort_keys=True)
        if key in self.up:
            return self.up[key][1]
        b = os.environ.get("MEMSTORE_BIN") or shutil.which("ampup-memory") or shutil.which("memstore")
        if not b:
            raise SystemExit("memory arms need the ampup-memory binary: put it on PATH or set MEMSTORE_BIN")
        with socket.socket() as sk:
            sk.bind(("127.0.0.1", 0))
            port = sk.getsockname()[1]
        os.makedirs(self.log_dir, exist_ok=True)
        log = open(os.path.join(self.log_dir, f"memstore-serve-{port}.log"), "w")
        proc = subprocess.Popen([b, "serve", "org", str(port), "bench", "--workspaces"], stdout=log, stderr=log,
                                env={**os.environ, "MEMSTORE_EXTRACT": "off", "MEMSTORE_COMPILE": "off",
                                     "MEMSTORE_ADVICE_LEARN": "off", **env})
        atexit.register(lambda: proc.poll() is None and proc.terminate())
        url = f"http://127.0.0.1:{port}"
        for _ in range(240):
            if proc.poll() is not None:
                raise SystemExit(f"memstore serve exited {proc.returncode}; see {log.name}")
            try:
                urllib.request.urlopen(f"{url}/health", timeout=2)
                break
            except urllib.error.HTTPError:
                break
            except (urllib.error.URLError, ConnectionError, TimeoutError):
                time.sleep(0.5)
        else:
            raise SystemExit(f"memstore serve didn't answer on {url}; see {log.name}")
        self.up[key] = (proc, url)
        return url


def mcp_tool(url, name, arguments):
    """One MCP tools/call over HTTP; the tool's text."""
    body = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}}
    req = urllib.request.Request(url, json.dumps(body).encode(), {"content-type": "application/json",
                                                                  "accept": "application/json, text/event-stream"})
    for attempt in range(4):
        try:
            with urllib.request.urlopen(req, timeout=120) as r:
                raw = r.read().decode()
            break
        except (urllib.error.URLError, ConnectionError, TimeoutError) as e:
            err = e
            time.sleep(2 ** attempt)
    else:
        raise InfraError(f"memstore {name}: {err}")
    if raw.startswith("event:") or raw.startswith("data:"):
        raw = next(l[5:].strip() for l in raw.splitlines() if l.startswith("data:"))
    out = json.loads(raw)
    if "error" in out:
        raise InfraError(f"memstore {name}: {out['error']}")
    return "".join(c.get("text", "") for c in out["result"].get("content") or [])


def stated(fact):
    """` (stated 2025-06-01)`: when a prefetched fact was first stated (its valid_from, microseconds), so the agent can
    tell a 2023 fact from a 2027 one; empty when memstore gave none."""
    t = fact.get("valid_from")
    if not isinstance(t, int) or t <= 0:
        return ""
    return f" (stated {dt.datetime.fromtimestamp(t / 1e6, dt.timezone.utc).date().isoformat()})"


def prefetch(url, request, what, note=None, dated=False):
    """The plugin's first-prompt context for `request`: get_advice's situation (when it has one) and the
    RECALL_K best-matching facts, worded as the plugin words them. `note`: the advice learned from rewarded runs
    for this request (the aip-advice arm), served first, as memstore's get_advice puts a situation's note before
    its linked procedures. `dated` (the arm's serve.dated_facts) says when each fact was first stated."""
    parts, shown, advised = [], {}, []
    if note:
        shown["note"] = note
        advised.append(note.strip())
    if "get_advice" in what:
        text = mcp_tool(url, "get_advice", {"question": request, "max_chars": 7500})
        shown["advice"] = text
        if text.startswith("Situation: "):
            advised.append(text.strip())
    if advised:
        parts.append(f"{ADVICE_LEAD}:\n" + "\n\n".join(advised))
    if "search_memory" in what:
        # format json: memstore's search_memory answers in compact text by default since 09516df; older builds
        # ignore it.
        text = mcp_tool(url, "search_memory", {"query": request, "k": RECALL_K, "format": "json"})
        try:
            facts = json.loads(text)
        except json.JSONDecodeError:
            facts = []
        # A bare list, or {"hits": [...]}: memstore answers a query that names a date (every DolphinBench request
        # starts with one) in the second form.
        if isinstance(facts, dict):
            facts = facts.get("hits")
        facts = facts if isinstance(facts, list) else []
        shown["facts"] = facts
        if facts:
            parts.append(f"{RECALL_LEAD}, facts that may bear on this. Each cites its source episodes; read one with "
                         "the memstore get_episode tool, search more with search_memory.\n"
                         + "".join(f"- {f.get('entity', '')} · {f.get('predicate', '')}: {f.get('value', '')}"
                                   f"{stated(f) if dated else ''}\n" for f in facts))
    return "\n\n".join(parts), shown


class DolphinBench(Adapter):
    def __init__(self, bench, session_dir):
        super().__init__(bench, session_dir)
        self.judge, self.judge_url, self.servers = None, None, Servers(os.path.join(session_dir, "memstore"))
        self.ov = ov_memory.Memory(os.path.join(session_dir, "openviking"), list(PERSONAS))

    def memory_arm(self, arm):
        return (arm.get("build") or {}).get("kind") == "goal"

    def preflight(self, arms, model, customer):
        fetch(self.bench)
        self.judge, self.judge_url = judge_shim.serve(0, workers=int(os.environ.get("DOLPHINBENCH_JUDGE_WORKERS", 2)))
        d = self.bench["dataset"]
        effort = (model.get("llm_args") or {}).get("effort")
        if harness(model) is claude:
            v = subprocess.run([claude.CLAUDE, "--version"], capture_output=True, text=True).stdout.strip()
            agent = {"claude": v, "model": model["llm"], "effort": effort,
                     "isolation": "claude -p --setting-sources '' --strict-mcp-config --disable-slash-commands "
                                  "--no-session-persistence --permission-mode dontAsk; tools: the run's MCP servers, "
                                  "and Bash for the files arm in Claude Code's sandbox (no writes outside the run's "
                                  "folder, no network); system prompt replaced"}
        else:
            v = subprocess.run([codex.CODEX, "--version"], capture_output=True, text=True).stdout.strip()
            agent = {"codex": v, "model": model["llm"], "effort": effort,
                     "isolation": "codex exec --ignore-user-config --ephemeral -s read-only; " +
                                  ", ".join(codex.OFF) + " off; skills out of context"}
        pins = {"dataset": {"repo": d["repo"], "commit": d["commit"], "manifest_sha256": d["manifest_sha256"]},
                "harness": agent,
                "judge": {**self.bench["judge"], "transport": "judge_shim.py: codex exec on the ChatGPT sign-in"}}
        mem = [a for a in arms if self.memory_arm(a)]
        if mem:
            b = (os.environ.get("MEMSTORE_BIN") or shutil.which("ampup-memory") or shutil.which("memstore")
                 or "ampup-memory")
            pins["memstore"] = {"binary": b, "binary_sha256": sha256(b) if os.path.exists(b) else None,
                                "version": subprocess.run([b, "--version"], capture_output=True, text=True).stdout.strip(),
                                "catalog": os.environ.get("MEMSTORE_REST_URI"),
                                "embed": os.environ.get("MEMSTORE_EMBED"),
                                "servers": {a["name"]: {"env": (a.get("serve") or {}).get("env") or {},
                                                        "url": self.servers.url((a.get("serve") or {}).get("env") or {})}
                                            for a in mem}}
        ova = [a for a in arms if ov_memory.openviking_arm(a)]
        if ova:   # what each OpenViking arm searches; the server's ports aren't pinned, so the session can carry on
            pins["openviking"] = {a["name"]: {**self.ov.serve(a), "advice": (a.get("advice") or {}).get("path"),
                                              "advice_lead": (a.get("serve") or {}).get("advice_lead")
                                              if a.get("advice") else None}
                                  for a in ova}
        m0 = [a for a in arms if ov_memory.mem0_arm(a)]
        if m0:   # what each mem0 arm searches: the Platform's memory counts, checked against its build's export
            pins["mem0"] = {a["name"]: self.ov.serve(a) for a in m0}
        return pins

    def describe(self, task, arm, model, customer, run):
        return f"{task} · {arm['name']} · {model['llm']} · run {run}"

    def note(self, arm, task):
        """The aip-advice arm's note for `task` (`serve.notes`: a folder of served/<task>.md, pinned by
        `serve.notes_sha256`); None without one."""
        d = (arm.get("serve") or {}).get("notes")
        if not d:
            return None
        from evals.adapters.dolphinbench import advice
        d = os.path.join(R.ROOT, d)
        want = arm["serve"].get("notes_sha256")
        if want and getattr(self, "_notes_ok", {}).get(d) is None:
            got = advice.served_sha256(os.path.dirname(d))
            if got != want:
                raise SystemExit(f"arm {arm['name']}: {d} has changed since the arm pinned it ({got})")
            self._notes_ok = {**getattr(self, "_notes_ok", {}), d: True}
        p = os.path.join(d, f"{task}.md")
        if not os.path.exists(p):
            raise InfraError(f"no served note for {task} in {d}")
        text = open(p).read().strip()
        return None if text == advice.NO_ADVICE else text

    def memory_url(self, arm, persona):
        b = specs.build(arm)
        if not b.get("pinned") or not isinstance(b.get("detail"), dict):
            raise SystemExit(f"arm {arm['name']}: {b.get('detail')}")
        m = b["detail"]
        q = f"org={m['workspace']}&team={persona}&at={m['snapshot']}"
        if m.get("branch") and m["branch"] != "main":
            q += f"&branch={m['branch']}"
        return f"{self.servers.url((arm.get('serve') or {}).get('env') or {})}/mcp?{q}", m

    def run_task(self, task, arm, model, customer, run):
        persona, n = parse_task(task)
        base = os.path.join(self.session_dir, "dolphinbench", arm["name"], f"run{run}")
        # The agent's run is kept before it is graded: a grading failure (the judge's limit) is retried by
        # grading the kept run again, as DolphinBench's runner reuses saved outputs, never by running the agent
        # again. The app server's call log it is graded from stays beside it.
        # DOLPHINBENCH_DEFER_GRADE=1 runs and keeps the agent's run only, then reports it ungraded (an infra
        # failure, so the runner leaves the task unscored): a later run of the same session grades what was kept.
        # For when the judge's model is at its ChatGPT limit and the agent's isn't.
        defer = bool(os.environ.get("DOLPHINBENCH_DEFER_GRADE"))
        kept = os.path.join(base, "agent", f"{task}.json")
        if os.path.exists(kept):
            if defer:
                raise InfraError("graded later: the agent's run is kept")
            with open(kept) as f:
                done = json.load(f)
            return self.grade(task, arm, model, run, base, persona, n, **done)
        prep = helper("prepare", base, persona, n)
        serve = arm.get("serve") or {}
        mcp = {"dolphinbench_apps": prep["apps"]}
        memory, context, shown = None, "", None
        if self.memory_arm(arm):
            url, memory = self.memory_url(arm, persona)
            # serve.as_of: task: every search (the prefetch's and the agent's) is asked from the test's own date,
            # so memstore ranks recency and reads values as of then, not as of the build's snapshot.
            if serve.get("as_of") == "task":
                url += f"&as_of={prep['date']}"
            mcp["memstore"] = {"url": url, "enabled_tools": serve.get("tools")}
            if serve.get("prefetch"):
                context, shown = prefetch(url, prep["dated_message"], serve["prefetch"], self.note(arm, task),
                                          dated=bool(serve.get("dated_facts")))
        elif ov_memory.gateway_arm(arm):
            # Generic memory: the persona's own collection through the session's read-only gateway, and for an arm
            # with `advice` (openviking-learned) its pinned file for this test, where a memstore arm's note goes. A mem0
            # arm's server keeps the name `openviking`: it is in the tool names the agent sees (mcp__openviking__...)
            # and the instructions it shares with openviking-runs, and memory_calls counts its calls by it.
            mcp["openviking"] = {"url": self.ov.url(arm, persona, task), "enabled_tools": serve.get("tools")}
            memory = ({"mem0": arm["build"]["spec"], "collection": ov_memory.HISTORY.format(persona=persona)}
                      if ov_memory.mem0_arm(arm) else
                      {"openviking": arm["build"]["spec"], "collection": ov_memory.COLLECTION.format(persona=persona)})
            if arm.get("advice"):
                text = ov_memory.advice(arm, task)
                shown = {"note": text}
                if text:
                    context = f"{serve.get('advice_lead') or OV_ADVICE_LEAD}:\n{text}"
        brief = instructions(persona, prep["date"], arm) + (f"\n\n{context}" if context else "")
        cwd = tempfile.mkdtemp(prefix=f"dolphinbench-{task}-")
        # serve.lean: the agent reaches memstore through lean.py's proxy (compact search results, k capped); the
        # prefetch above read memstore directly.
        lean_cfg = serve.get("lean")
        proxy = lean.Proxy(mcp["memstore"]["url"], **(lean_cfg if isinstance(lean_cfg, dict) else {})) \
            if lean_cfg and "memstore" in mcp else None
        if proxy:
            mcp["memstore"]["url"] = proxy.__enter__().url
        try:
            if serve.get("files") == "history":
                shutil.copytree(history_files(persona), os.path.join(cwd, "history"))
            args = model.get("llm_args") or {}
            agent = harness(model)
            r = agent.run(prep["dated_message"], model["llm"], args.get("effort", "high"), cwd, instructions=brief, mcp=mcp,
                          shell=bool(serve.get("shell")), timeout=int(args.get("timeout", 1800)))
            calls = (claude.calls_of if agent is claude else calls_of)(r["events"])
            breach = breaches(calls, cwd)
        finally:
            shutil.rmtree(cwd, ignore_errors=True)
            if proxy:
                proxy.__exit__(None, None, None)
        if r["error"]:
            raise InfraError(f"{'claude' if agent is claude else 'codex'}: {r['error']}")
        done = {"prep": prep, "brief": brief, "memory": memory, "shown": shown, "calls": calls, "breach": breach,
                "r": {k: r.get(k) for k in ("events", "text", "usage", "seconds", "usd")}}
        os.makedirs(os.path.dirname(kept), exist_ok=True)
        with open(kept + ".tmp", "w") as f:
            json.dump(done, f, ensure_ascii=False, default=str)
        os.replace(kept + ".tmp", kept)
        if defer:
            raise InfraError("graded later: the agent's run is kept")
        return self.grade(task, arm, model, run, base, persona, n, **done)

    def grade(self, task, arm, model, run, base, persona, n, prep, brief, memory, shown, calls, breach, r):
        # The grader names the judge's deployment (DOLPHINBENCH_JUDGE_DEPLOYMENT); judge_shim.py answers with
        # that model. The benchmark spec says which.
        env = {"DOLPHINBENCH_JUDGE_BACKEND": "azure", "AZURE_OPENAI_ENDPOINT": self.judge_url,
               "AZURE_OPENAI_API_KEY": "codex-sign-in", "DOLPHINBENCH_JUDGE_DEPLOYMENT": self.bench["judge"]["model"],
               "DOLPHINBENCH_JUDGE_REASONING_EFFORT": self.bench["judge"].get("reasoning_effort", "medium")}
        try:
            g = helper("grade", base, persona, n, env=env)
        except InfraError:
            g = helper("grade", base, persona, n, env=env)  # one more try: judge calls are retried inside too
        trace_dir = os.path.join(self.session_dir, "traces", arm["name"], f"run{run}")
        os.makedirs(trace_dir, exist_ok=True)
        trace = os.path.join(trace_dir, f"{task}.json")
        with open(trace, "w") as f:
            json.dump({"task": task, "persona": persona, "arm": arm["name"], "request": prep["dated_message"],
                       "instructions": brief, "memory": memory, "prefetched": shown,
                       "tool_calls": calls, "answer": r["text"], "usage": r["usage"], "seconds": r["seconds"],
                       "isolation_breaches": breach, "grade": g, "events": r["events"]}, f, indent=1,
                      ensure_ascii=False, default=str)
        u = r["usage"]
        return {"attrs": {"persona": persona, "checks": g["total_checks"],
                          "app_calls": len(g["calls"]),
                          "memory_calls": sum(c["server"] in ("memstore", "openviking") for c in calls),
                          "shell_calls": sum(c["server"] == "shell" for c in calls)},
                "metrics": {"passed": None if breach else float(g["passed"]),
                            "checks_passed": (g["passed_checks"] / g["total_checks"]) if g["total_checks"] else None},
                "grader": {"judge": self.bench["judge"]["model"], "transport": "codex", "passed": g["passed"],
                           "checks": [{"name": d.get("name"), "ok": d.get("ok"), "reason": (d.get("reason") or "")[:300]}
                                      for d in g["details"]]},
                "cost_usd": 0.0, "tokens_in": u.get("input_tokens"), "tokens_out": u.get("output_tokens"),
                "steps": len(calls), "latency_s": r["seconds"], "trace": R.rel(trace),
                "error": f"isolation: the shell read outside its folder: {breach[0]}" if breach else None,
                "setup": {"model": model["llm"], "effort": (model.get("llm_args") or {}).get("effort", "high"),
                          "list_usd": r["usd"] if r.get("usd") is not None else list_usd(u), "cached_input_tokens": u.get("cached_input_tokens"),
                          "reasoning_tokens": u.get("reasoning_output_tokens"),
                          "memory": {k: memory[k] for k in ("workspace", "branch", "snapshot") if k in memory} if memory else None}}
