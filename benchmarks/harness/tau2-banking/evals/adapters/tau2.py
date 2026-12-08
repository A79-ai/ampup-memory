"""τ²-bench banking: one task, one arm, one tau2-bench run, as viewer/retry.py runs a retry.

The arm's spec gives the retrieval config, the model spec the agent, the benchmark spec the customer
and judge. Each task is its own `tau2 run --task-ids <task> --num-trials 1`, so arms can be
interleaved task by task. Afterwards, following the harness rules:
1. encrypted reasoning is stripped;
2. the action checks are regraded with the action-args fix;
3. the trace is written with documents as references;
4. the raw results are trimmed to what the trace doesn't hold, and a goal arm's playbook is stored once
   (trace_store.add_prompt) instead of in every raw result.
Files go to the session folder:
- the trace to traces/<arm>/run<k>/<task>.json;
- the raw results to raw/<arm>/run<k>/<task>.results.json.

A memstore arm (`retrieval_config: memstore`, `memstore_goal` or `memstore_advice`) reads its build where it is
pinned, and tau2 runs through suites/tau-banking-97-memstore/adapters/memstore_tau.py, which registers the
retriever. The adapter serves the build for the session:
- a `serve --local` store (`store: local` in its spec): `memstore serve <scope> --local <store>`, one server per arm,
  on this machine or a VM, where evals/remote.py unpacks a copy at the same path;
- a workspace build: the catalog with `memstore serve --workspaces`, the build's workspace, team and snapshot in
  the headers. `memstore_goal` reads a goal build's branch snapshot (`build: {kind: goal}`): the goal's facts and
  its AIP procedures.
`memstore_advice` is `memstore` plus the advice the arm pins per task (`advice: {kind: files, path, sha256}`), in
the system prompt; each row's attrs name the situation the task's advice was routed to.

Judging: tau2 checks the database and the actions in the run, with no model. Natural-language assertions (task_102's
one, `reward_basis: [DB, NL_ASSERTION]`) are judged after the run, on the laptop, through Codex (`judge: {via: codex}`):
- in the run, tau2 runs through evals/adapters/drivers/tau2_cli.py, which defers its NL-assertion judge: no model is
  called, and the row is pending (`grader.pending`, pass and reward null, the reward without the assertions kept);
- `python -m evals judge tau2-banking --session S` (which `remote watch` runs after collecting) judges each pending
  conversation with tau2's own judge, its one model call made by `codex exec` (drivers/tau2_nl_judge.py), multiplies
  the verdict in as tau2 combines its reward_basis (`combine`), and rewrites the rows and traces.
So a run needs only an OpenRouter key.

An OpenViking arm (`build: {kind: openviking}`) gets its build's workspace served by `openviking-server` for the
session, embedding queries through OpenRouter (the key from the harness's .env), and OPENVIKING_URL points tau2 at it.
Arms reading the same build (`openviking`, `openviking-learned`) share one server: OpenViking locks a workspace's data
directory against a second one. Before the run its collection must hold one folder per document, and every run's results must
say it searched exactly that collection (`info.retrieval_index`). An OpenViking arm with `advice` (`openviking-learned`:
retrieval config `openviking_learned`, registered by the arm's own module, `tau2: {register: ...}`) also gets its pinned
folder's `<task>.md` in the system prompt, as `memstore_advice` does (OPENVIKING_ADVICE_DIR and _SHA256S).

A mem0 arm (`build: {kind: mem0}`, retrieval config `mem0_or`) reads its build's mem0 open source store
(evals/builds/mem0.py): MEM0_OSS_STORE points tau2 at it, each tau2 process searches its own copy, and the query
embeddings go through OpenRouter. Every run's results must say it searched that build (`info.retrieval_index`).
"""
import atexit
import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
from pathlib import Path

from evals import infra
from evals import results as R
from evals.adapters import Adapter, InfraError

SUITE_TOOLS = os.path.join(R.ROOT, "suites", "tau-banking-10")
CODEX_BIN = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin"
STRIP = ("codex_reasoning", "encrypted_content", "reasoning_details")
TIMEOUT_S = 3600
# The retrieval configs memstore_tau.py registers: their arms read a memstore build served for the session.
MEMSTORE_CONFIGS = {"memstore", "memstore_goal", "memstore_advice"}
def _store_headers(m, scope):
    """The memstore headers a built store is read with (was evals.builds.replay.headers): a `serve --local` store
    serves one scope and takes none; a workspace build is read at its snapshot, in its team for a team scope."""
    if (m.get("store") or {}).get("kind") == "local":
        return {}
    h = {"x-memstore-org": m["workspace"], "x-memstore-at": m["snapshot"]}
    if scope.startswith("team:"):
        h["x-memstore-team"] = scope[5:]
    return h


MEMSTORE_TAU = os.path.join(R.ROOT, "suites", "tau-banking-97-memstore", "adapters", "memstore_tau.py")
DRIVERS = os.path.join(R.ROOT, "evals", "adapters", "drivers")
TAU2_CLI = os.path.join(DRIVERS, "tau2_cli.py")          # tau2's CLI, its NL-assertion judge deferred
NL_JUDGE = os.path.join(DRIVERS, "tau2_nl_judge.py")     # tau2's NL-assertion judge, through `codex exec`
NL = "NL_ASSERTION"
# tau2's reward parts, grouped as evaluator.evaluate_simulation multiplies them: a group counts when the task's
# reward_basis names one of its parts
GROUPS = (("DB", "ENV_ASSERTION"), ("ACTION",), (NL,), ("COMMUNICATE",))
# Searches a served memstore store answers before the run, as KB_search asks them (passages, the top 10 distinct
# documents): the manifest records what came back, so a VM's answers can be compared with the laptop's (the Linux and
# macOS builds embed queries on different CPUs).
PROBES = ["overdraft fee on a checking account", "replace a lost debit card", "wire transfer limits",
          "dispute a credit card charge", "close a savings account", "business account monthly maintenance fee",
          "how do I report fraud", "credit card annual fee waiver", "change my mailing address",
          "foreign transaction fees"]


def probe(post, ranking, top_k=10, limit=20):
    """[[query, [document id, ...]], ...] for PROBES, as memstore_tau.py's KB_search ranks them."""
    out = []
    for q in PROBES:
        res = post("/query", [[0, {"find": "passages", "text": q, "limit": limit, **ranking}]])[0][1]
        docs = []
        for hit in res.get("results") or []:
            d = str(hit.get("source", "")).removeprefix("kb:")
            if d not in docs:
                docs.append(d)
            if len(docs) == top_k:
                break
        out.append([q, docs])
    return out


def _tools():
    if SUITE_TOOLS not in sys.path:
        sys.path.insert(0, SUITE_TOOLS)
    import export_traces
    import regrade_actions
    import score
    import trace_store
    return export_traces, regrade_actions, score, trace_store


def _free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _priced(sim, role, price):
    """A role's model calls at its list price, from the usage tau2 recorded on its messages; None without usage."""
    use = [m["usage"] for m in sim["messages"] if m.get("role") == role and m.get("usage")]
    if not use or not price:
        return None
    return sum((u.get("prompt_tokens") or 0) * price["in"] + (u.get("completion_tokens") or 0) * price["out"]
               for u in use) / 1e6


def _shim_cost(sim):
    """The API-equivalent cost Claude Code reported for the agent's calls (evals/claude_shim.py's `usage.cost`, kept in
    each assistant message's raw_data); None if a call has none."""
    got = [((m.get("raw_data") or {}).get("usage") or {}).get("cost") for m in sim["messages"]
           if m.get("role") == "assistant" and m.get("raw_data")]
    return round(sum(got), 8) if got and all(isinstance(c, (int, float)) for c in got) else None


def _cost(sim, model, customer):
    """(cost_usd, basis). tau2's own cost comes from litellm's price list, which prices models it doesn't know at $0
    (Claude Haiku 5.5 and GPT-5.2 on OpenRouter): a side tau2 billed at $0 is priced from its tokens at the list price
    its spec records (`price`, USD per million tokens). A cost nobody reported, such as a Codex sign-in's, stays missing.
    An agent on Claude Code's subscription (`via: claude-shim`) costs what Claude Code reported, API-equivalent and not
    billed, and the basis says so; the customer's is still what OpenRouter charged."""
    agent, user = sim.get("agent_cost"), sim.get("user_cost")
    basis = "tau2"
    if model.get("via") == "claude-shim":
        agent = _shim_cost(sim)
        basis = "agent: Claude Code's API-equivalent cost per call (not billed); customer: tau2"
    if not agent:
        a = _priced(sim, "assistant", model.get("price"))
        agent, basis = (a, "list price × tokens") if a is not None else (agent, basis)
    if not user:
        u = _priced(sim, "user", (customer or {}).get("price"))
        user, basis = (u, "list price × tokens") if u is not None else (user, basis)
    if not agent and not user:
        return None, None
    return round((agent or 0) + (user or 0), 6), basis


def cost_parts(sim, model, customer):
    """{agent, customer}: a shim agent's row splits its cost, the agent's API-equivalent (not billed) and the
    customer's OpenRouter charge; None for any other agent, whose row's cost is all billed."""
    if model.get("via") != "claude-shim":
        return None
    user = sim.get("user_cost") or _priced(sim, "user", (customer or {}).get("price"))
    return {"agent_api_equivalent": _shim_cost(sim), "customer_openrouter": round(user, 6) if user else user}


def dotenv(path):
    """KEY=value lines of a .env file (no shell), {} if it isn't there."""
    out = {}
    if os.path.exists(path):
        for line in open(path):
            m = re.match(r"\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)$", line)
            if m and not line.lstrip().startswith("#"):
                out[m.group(1)] = m.group(2).strip().strip("'\"")
    return out


def advice_pins(arm):
    """{file name: sha256} of an advice arm's served folder, checked against the arm's pin."""
    from evals import specs
    a = arm.get("advice") or {}
    if a.get("kind") != "files":
        raise SystemExit(f"arm {arm['name']}: its advice must be `advice: {{kind: files, path, sha256}}`")
    folder = specs.path(a["path"])
    if not os.path.isdir(folder):
        raise SystemExit(f"arm {arm['name']}: no advice folder {a['path']}")
    got = specs.content_hash(a["path"])
    if got != a.get("sha256"):
        raise SystemExit(f"arm {arm['name']}: {a['path']} isn't the advice its spec pins (sha256 {got})")
    return {f: hashlib.sha256(open(os.path.join(folder, f), "rb").read()).hexdigest()
            for f in sorted(os.listdir(folder)) if f.endswith(".md")}


def situation(text):
    """The situation key a served advice file names on its first line (`Situation: `<key>``), else None."""
    m = re.match(r"\s*Situation:\s*`([^`]+)`", text)
    return m.group(1) if m else None


def memstore_sha():
    from evals.builds import memstore
    h = hashlib.sha256()
    with open(memstore.binary(), "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def t2(arm):
    """The retrieval config an arm is served as: its own, or the one it `extends` (an arm's own module registering a
    config that is a memstore config plus something, as compute_tools_tau.py's `memstore_advice_compute` is
    `memstore_advice` plus three tools: its memstore build and advice are served as the base config's)."""
    t = arm.get("tau2") or {}
    return t.get("extends") or t.get("retrieval_config")


# Prompt caching (the spec's `harness.prompt_caching`; evals/MINI.md, Cost). Each τ² model call resends the whole
# conversation, so every call's prompt starts with the previous call's.
# - Anthropic models on OpenRouter cache only at explicit cache_control breakpoints, which tau2 doesn't send: litellm
#   puts them on the system message (the tools and the policy) and on the last message, so each call reads the
#   previous call's prompt from the cache and writes only what it adds. Two of Anthropic's four breakpoints; Haiku
#   5.5 caches prefixes from 512 tokens. Only the markers change in the request (tests/test_tau2_caching.py).
# - OpenAI models cache by themselves; `prompt_cache_key`, one per conversation, routes a conversation's calls to the
#   machines holding its prefix, where τ²'s customers all start with the same guidelines.
# - Either way the key is OpenRouter's sticky-routing key, so a conversation stays with the provider that cached it.
ANTHROPIC_BREAKPOINTS = [{"location": "message", "role": "system"}, {"location": "message", "index": -1}]


def cache_args(llm, conversation):
    """The litellm arguments that cache one conversation's calls to `llm`: {} for a model not on OpenRouter."""
    if not llm.startswith("openrouter/"):
        return {}
    key = {"prompt_cache_key": "tau2-" + hashlib.sha256(conversation.encode()).hexdigest()[:24]}
    if llm.startswith("openrouter/anthropic/"):
        return {"cache_control_injection_points": ANTHROPIC_BREAKPOINTS, **key}
    return key


def _strip(obj):
    if isinstance(obj, dict):
        return {k: _strip(v) for k, v in obj.items() if k not in STRIP}
    if isinstance(obj, list):
        return [_strip(v) for v in obj]
    return obj


class Tau2(Adapter):
    def __init__(self, bench, session_dir):
        super().__init__(bench, session_dir)
        h = bench["harness"]["path"]
        self.harness = Path(h if os.path.isabs(h) else os.path.join(R.ROOT, h))
        self._served = {}
        self._prompts = {}
        self._ov = {}        # arm -> (OpenViking server, collection, documents)
        self._ov_ws = {}     # workspace -> (its one openviking-server, collection, documents)
        self._probes = {}    # arm -> what a served store answered PROBES with
        self._stores = {}    # (store, scope, groups) -> its one `serve --local`
        self._mem0 = {}      # arm -> its mem0 build's manifest

    def _serve_openviking(self, arm):
        """An OpenViking arm's build, served by openviking-server for this session: {OPENVIKING_URL}."""
        if arm["name"] in self._served:
            return self._served[arm["name"]]
        from evals import builds, workspaces
        from evals.builds import openviking
        spec = builds.spec(arm["build"]["spec"])
        m = builds.built(spec)
        if not m:
            raise SystemExit(f"arm {arm['name']}: {spec['ref']} hasn't been built here (python -m evals build {spec['ref']})")
        ws = openviking.workspace(m, os.path.join(workspaces.WORK, "recorded"))
        key = os.environ.get("OPENROUTER_API_KEY") or dotenv(str(self.harness / ".env")).get("OPENROUTER_API_KEY")
        if not key:
            raise SystemExit(f"arm {arm['name']}: OpenViking embeds queries through OpenRouter; no OPENROUTER_API_KEY "
                             f"here or in {self.harness / '.env'}")
        # One server owns a workspace: arms reading the same build (openviking and openviking-learned) share it, as
        # OpenViking locks its data directory against a second server (DataDirectoryLocked).
        if ws not in self._ov_ws:
            srv = openviking.Server(spec, ws, _free_port(), key)
            atexit.register(srv.close)
            coll, want = spec["openviking"]["collection"], spec["openviking"].get("documents")
            got = srv.count(coll)
            if want and got != want:
                raise SystemExit(f"arm {arm['name']}: {coll} holds {got} folders, not the {want} documents its build has")
            self._ov_ws[ws] = (srv, coll, got)
        srv, coll, got = self._ov_ws[ws]
        self._ov[arm["name"]] = (srv, coll, got)
        env = {"OPENVIKING_URL": srv.url}
        if arm.get("advice"):   # what it learned, pinned per task, in the system prompt (openviking_learned_tau.py)
            from evals import specs
            env.update(OPENVIKING_ADVICE_DIR=specs.path(arm["advice"]["path"]),
                       OPENVIKING_ADVICE_SHA256S=json.dumps(advice_pins(arm)))
        self._served[arm["name"]] = env
        return env

    def _serve_mem0(self, arm):
        """A mem0 arm's store, as tau2's mem0_or retrieval config reads it: {MEM0_OSS_STORE}."""
        if arm["name"] in self._served:
            return self._served[arm["name"]]
        from evals import builds
        from evals.builds import mem0
        spec = builds.spec(arm["build"]["spec"])
        m = builds.built(spec)
        if not m:
            raise SystemExit(f"arm {arm['name']}: {spec['ref']} hasn't been built here (python -m evals build {spec['ref']})")
        self._mem0[arm["name"]] = m
        self._served[arm["name"]] = {"MEM0_OSS_STORE": mem0.store(m)}
        return self._served[arm["name"]]

    def _serve(self, arm):
        """The memstore settings for a memstore arm: its build served for this session, pinned to its snapshot."""
        if arm["name"] in self._served:
            return self._served[arm["name"]]
        from evals import workspaces
        from evals.builds import memstore
        b = arm["build"]
        if b.get("kind") == "goal":
            m = workspaces.goal_build(b["benchmark"], b["id"])
            if not m or not m.get("ok") or b["goal"] not in m.get("snapshots", {}):
                raise SystemExit(f"arm {arm['name']}: {b['benchmark']} build {b['id']} with goal {b['goal']} "
                                 f"isn't here (python -m evals build {b['benchmark']})")
            scope, snap = m["scope"], m["snapshots"][b["goal"]]["snapshot"]
            spec = {"memstore": {"env": (m.get("memstore") or {}).get("embed") or {}}}
            corpus = os.path.join(R.ROOT, os.path.dirname(m["logs"]), "corpus", "episodes.jsonl")
            if not os.path.exists(corpus):
                corpus = self._corpus(b["benchmark"])
            headers = {"x-memstore-org": m["workspace"], "x-memstore-at": snap}
            if "/" in scope:
                headers["x-memstore-team"] = scope.split("/", 1)[1]
            goal = b["goal"]
        else:
            from evals import builds
            spec = builds.spec(b["spec"])
            m = builds.built(spec)
            if not m:
                raise SystemExit(f"arm {arm['name']}: {b['spec']} hasn't been built here (python -m evals build {b['spec']})")
            headers, corpus, goal = _store_headers(m, b["scope"]), None, None
        port = (arm.get("serve") or {}).get("port") or _free_port()
        groups = (arm.get("serve") or {}).get("groups", "bench")
        if memstore.local(spec):
            store = m["store"]["path"]
            if not os.path.isdir(store):
                raise SystemExit(f"arm {arm['name']}: no store at {store} (unpack {m['store']['archive']} there)")
            # One server owns a store: arms reading the same store and scope (memstore and ampup-goal) share it.
            key = (store, b["scope"], groups)
            if key not in self._stores:
                if any(k[0] == store for k in self._stores):
                    raise SystemExit(f"arm {arm['name']}: another arm serves another scope of {store}; one server "
                                     "owns a store")
                self._stores[key] = memstore.LocalServer(spec, store, b["scope"], port, groups)
                atexit.register(self._stores[key].close)
            srv = self._stores[key]
            self._probes[arm["name"]] = probe(srv.post, (arm.get("serve") or {}).get("ranking") or {})
        else:
            srv = memstore.Server(spec, port, groups)
            atexit.register(srv.close)
        env = {"MEMSTORE_URL": srv.url + "/mcp", "MEMSTORE_HEADERS": json.dumps(headers),
               "MEMSTORE_RANKING": json.dumps((arm.get("serve") or {}).get("ranking") or {})}
        if goal:
            # memstore_tau.py writes the playbook it served here; run_task stores it once (trace_store.add_prompt)
            out = os.path.join(tempfile.gettempdir(), f"evals-playbook-{os.getpid()}-{arm['name']}.md")
            env.update(MEMSTORE_GOAL=goal, MEMSTORE_EPISODES=corpus, MEMSTORE_PLAYBOOK_OUT=out)
            self._prompts[arm["name"]] = {"build": b["id"], "goal": goal, "snapshot": snap, "workspace": m["workspace"]}
        if t2(arm) == "memstore_advice":
            from evals import specs
            env.update(MEMSTORE_ADVICE_DIR=specs.path(arm["advice"]["path"]),
                       MEMSTORE_ADVICE_SHA256S=json.dumps(advice_pins(arm)))
        self._served[arm["name"]] = env
        return env

    def _corpus(self, bench):
        """A benchmark's corpus made again from memory.yaml, for mapping episodes to documents."""
        import shlex
        from evals import workspaces
        out = os.path.join(self.session_dir, "corpus", bench)
        cmd = workspaces.memory()[bench]["corpus"]["make"].format(out=shlex.quote(out))
        subprocess.run(cmd, shell=True, cwd=R.ROOT, check=True, capture_output=True)
        return os.path.join(out, "episodes.jsonl")

    def setup(self, arm, model, customer):
        """The tau2 settings this arm, model and customer resolve to (compare viewer/retry.py's resolve)."""
        t = arm.get("tau2") or {}
        caching = self.caching(model["llm"], customer["llm"])
        return {"agent": model["llm"], "agent_args": model.get("llm_args"),
                "user": customer["llm"], "user_args": customer.get("llm_args"),
                "retrieval": t["retrieval_config"], "retrieval_kwargs": t.get("retrieval_config_kwargs"),
                **({"register": t["register"]} if t.get("register") else {}),
                "max_steps": (self.bench.get("budget") or {}).get("max_steps"), "env": dict(model.get("env") or {}),
                **({"caching": caching} if caching else {})}

    def caching(self, agent, user):
        """What the run caches, for the rows and the manifest: each side's cache arguments, the key per conversation."""
        if not self.bench["harness"].get("prompt_caching"):
            return {}
        out = {}
        for side, llm in (("agent", agent), ("user", user)):
            a = cache_args(llm, "")
            if a:
                out[side] = {**a, "prompt_cache_key": "one per conversation"}
        return out

    def retries(self):
        """How tau2 retries (the spec's `harness.retries`): litellm's per-call `llm_args`, and tau2's own rerun of a
        simulation whose calls still failed (`max_retries`, `retry_delay` s apart)."""
        return self.bench["harness"].get("retries") or {}

    def llm_args(self, llm, args, conversation=None):
        """A model's arguments with the spec's litellm retry settings and, for one conversation, its prompt caching
        (`cache_args`); a Codex model (not litellm) as it is."""
        extra = {} if llm.startswith("codex/") else self.retries().get("llm_args") or {}
        cache = cache_args(llm, conversation) if conversation and self.bench["harness"].get("prompt_caching") else {}
        return {**(args or {}), **extra, **cache} or None

    def nl_judge(self):
        """Who judges natural-language assertions, after the run: `codex:<model>`. Every model judge runs after the
        run, on the laptop, through Codex (`judge: {model, via: codex}`); none runs in it."""
        j = self.bench.get("judge") or {}
        if j.get("via") != "codex" or not j.get("model"):
            raise SystemExit(f"{self.bench['name']}: NL assertions are judged after the run through Codex; its judge "
                             "needs `model` and `via: codex`")
        return f"codex:{j['model']}"

    def command(self, s, task, save_to):
        # tau2's own CLI through tau2_cli.py: its NL-assertion judge deferred, and for a memstore config memstore_tau.py
        # registering it first.
        tau2 = [str(self.harness / ".venv/bin/python"), TAU2_CLI, "--nl-after", self.nl_judge()]
        if s.get("register"):   # the arm's own module registers its configs (openviking_learned_tau.py)
            from evals import specs
            tau2 += ["--register", specs.path(s["register"])]
        elif s["retrieval"] in MEMSTORE_CONFIGS:
            tau2 += ["--register", MEMSTORE_TAU]
        cmd = [*tau2, "run", "--domain", self.bench["harness"]["domain"],
               "--retrieval-config", s["retrieval"], "--agent-llm", s["agent"]]
        # one conversation per command (a task, once): save_to names it, and keys its prompt caching
        agent_args = self.llm_args(s["agent"], s["agent_args"], save_to)
        user_args = self.llm_args(s["user"], s["user_args"], save_to)
        if agent_args:
            cmd += ["--agent-llm-args", json.dumps(agent_args)]
        cmd += ["--user-llm", s["user"]]
        if user_args:
            cmd += ["--user-llm-args", json.dumps(user_args)]
        cmd += ["--task-ids", task, "--num-trials", "1", "--save-to", save_to, "--auto-resume"]
        rt = self.retries()
        for k in ("max_retries", "retry_delay"):
            if rt.get(k) is not None:
                cmd += [f"--{k.replace('_', '-')}", str(rt[k])]
        if s["retrieval_kwargs"]:
            cmd += ["--retrieval-config-kwargs", json.dumps(s["retrieval_kwargs"])]
        if s["max_steps"]:
            cmd += ["--max-steps", str(s["max_steps"])]
        return cmd

    def served_env(self, arm):
        """What tau2's environment needs for an arm's memory: a memstore or OpenViking server's settings, else {}."""
        if t2(arm) in MEMSTORE_CONFIGS:
            return self._serve(arm)
        if (arm.get("build") or {}).get("kind") == "openviking":
            return self._serve_openviking(arm)
        if (arm.get("build") or {}).get("kind") == "mem0":
            return self._serve_mem0(arm)
        return {}

    def preflight(self, arms, model, customer):
        from evals.session import git_pin
        if not (self.harness / ".venv/bin/tau2").exists():
            raise SystemExit(f"no tau2-bench at {self.harness} (install it with uv, see its README)")
        judge = self.nl_judge()
        missing = [a["name"] for a in arms if a["tau2"]["retrieval_config"] not in MEMSTORE_CONFIGS
                   and not a["tau2"].get("register") and subprocess.run(
            ["grep", "-rlq", f'"{a["tau2"]["retrieval_config"]}"', "src/tau2"], cwd=self.harness).returncode]
        for a in arms:   # an arm's own module registers its config
            if a["tau2"].get("extends") and not a["tau2"].get("register"):
                raise SystemExit(f"arm {a['name']}: a config that extends {a['tau2']['extends']} is registered by the "
                                 "arm's own module (`tau2: {register: ...}`)")
            if a["tau2"].get("register"):
                from evals import specs
                text = open(specs.path(a["tau2"]["register"])).read()
                if f'"{a["tau2"]["retrieval_config"]}"' not in text:
                    raise SystemExit(f"arm {a['name']}: {a['tau2']['register']} registers no {a['tau2']['retrieval_config']}")
        if missing:
            raise SystemExit(f"{self.harness} has no retrieval config for arms {', '.join(missing)}; "
                             "apply the adapters in that suite's adapters/ folder (see its README)")
        if model["llm"].startswith("codex/") and not os.path.isdir(CODEX_BIN):
            raise SystemExit(f"model {model['name']} needs the Codex CLI at {CODEX_BIN}")
        if model.get("via") == "claude-shim":   # the laptop's shim, through this VM's tunnel (evals/remote.py)
            from evals.adapters.orca import shim_reachable
            shim_reachable(model)
        patches = {}
        pinned = (git_pin(str(self.harness)) or {}).get("patches") if not (self.harness / ".git").exists() else None
        for p in self.bench["harness"].get("patches") or []:
            if pinned is not None:  # a copy on a VM: checked where it was copied from (evals.remote)
                applied = pinned.get(p) == "applied"
            else:
                applied = subprocess.run(["git", "-C", str(self.harness), "apply", "--check", "-R",
                                          os.path.join(R.ROOT, p)], capture_output=True).returncode == 0
            patches[p] = "applied" if applied else "not applied (the runner regrades every task anyway)"
        from evals import builds
        served, ov, m0 = {}, {}, {}
        for a in arms:
            env = self.served_env(a)
            if t2(a) in MEMSTORE_CONFIGS:
                b = a.get("build") or {}
                m = builds.built(builds.spec(b["spec"])) if b.get("spec") else None
                served[a["name"]] = ({"store": m["store"]["path"], "scope": b.get("scope"),
                                      "archive_sha256": m["store"]["sha256"],
                                      "memstore_bin_sha256": memstore_sha(), "probe": self._probes.get(a["name"])}
                                     if m and m.get("store") else json.loads(env["MEMSTORE_HEADERS"]))
                if t2(a) == "memstore_advice":
                    served[a["name"]]["advice"] = {"path": a["advice"]["path"], "sha256": a["advice"]["sha256"]}
            elif a["name"] in self._ov:
                srv, coll, n = self._ov[a["name"]]
                ov[a["name"]] = {"collections": {coll: n}}
                if a.get("advice"):
                    ov[a["name"]]["advice"] = {"path": a["advice"]["path"], "sha256": a["advice"]["sha256"]}
            elif a["name"] in self._mem0:
                m = self._mem0[a["name"]]
                m0[a["name"]] = {"build": m["id"], "store": m["store"]["path"], "archive_sha256": m["store"]["sha256"],
                                 "memories": (m.get("made") or {}).get("memories")}
        return {"harness": git_pin(str(self.harness)), "patches": patches,
                "nl_assertions": f"after the run: {judge} (python -m evals judge)",
                **({"retries": self.retries()} if self.retries() else {}),
                **({"prompt_caching": self.caching(model["llm"], customer["llm"])} if customer else {}),
                **({"memstore": served} if served else {}), **({"openviking": ov} if ov else {}),
                **({"mem0": m0} if m0 else {})}

    def _save_to(self, task, arm, run):
        return f"evals_{os.path.basename(self.session_dir)}_{arm['name']}_r{run}_{task}"

    def describe(self, task, arm, model, customer, run):
        s = self.setup(arm, model, customer)
        env = " ".join(f"{k}={v}" for k, v in s["env"].items())
        return f"{env + ' ' if env else ''}{' '.join(self.command(s, task, self._save_to(task, arm, run)))}"

    def run_task(self, task, arm, model, customer, run):
        export_traces, regrade_actions, score, trace_store = _tools()
        s = self.setup(arm, model, customer)
        save_to = self._save_to(task, arm, run)
        from evals.adapters import openrouter_only
        env = {**os.environ, **s["env"], "PATH": f"{CODEX_BIN}:{os.environ['PATH']}"}
        env.update(self.served_env(arm))
        env.pop("TAU2_NL_ASSERTIONS_LLM", None)   # no NL judge model in the run: tau2_cli.py defers it
        env = openrouter_only(env)                # and no API key but OpenRouter's
        try:
            r = subprocess.run(self.command(s, task, save_to), cwd=self.harness, env=env,
                               capture_output=True, text=True, timeout=TIMEOUT_S)
        except subprocess.TimeoutExpired:
            raise InfraError(f"tau2 run timed out after {TIMEOUT_S} s", kind="harness")
        if r.returncode:
            raise InfraError(f"tau2 exited {r.returncode}: {(r.stderr or r.stdout).strip()[-300:]}", kind="harness")
        src = self.harness / f"data/simulations/{save_to}/results.json"
        if not src.exists():
            raise InfraError(f"tau2 wrote no {src}", kind="harness")
        raw = _strip(json.load(open(src)))
        if arm["name"] in self._ov:   # the run searched exactly the collection its build holds
            _, coll, n = self._ov[arm["name"]]
            got = ((raw.get("info") or {}).get("retrieval_index") or {}).get("collections")
            if got != {coll: n}:
                raise InfraError(f"tau2 searched {got}, not {{{coll}: {n}}}")
        if arm["name"] in self._mem0:   # the run searched the mem0 store its build pins
            want = self._mem0[arm["name"]]["id"]
            got = ((raw.get("info") or {}).get("retrieval_index") or {}).get("build")
            if got != want:
                raise InfraError(f"tau2 searched mem0 build {got}, not {want}")
        sims = [x for x in raw.get("simulations") or [] if x.get("task_id") == task and x.get("reward_info")]
        if not sims:   # say why: the simulations' termination, their error (tau2's infrastructure_error), what tau2 printed
            mine = [x for x in raw.get("simulations") or [] if x.get("task_id") == task]
            ended = [x.get("termination_reason") for x in mine]
            errs = "; ".join(str((x.get("info") or {}).get("error") or "") for x in mine if (x.get("info") or {}).get("error"))
            said = " | ".join(x.strip() for x in (r.stderr or r.stdout or "").strip().splitlines()[-6:] if x.strip())
            kind, wait = infra.classify(f"{errs} {said}")   # OpenRouter's 402 or 429, with its Retry-After, says so
            raise InfraError(f"no graded simulation of {task} (ended: {ended or 'none'})"
                             + (f": {errs[-900:]}" if errs else "") + f": {said[-600:]}",
                             kind=kind or "no_verdict", retry_after=wait)
        raw["simulations"] = [sims[-1]]
        raw["tasks"] = [t for t in raw.get("tasks") or [] if t.get("id") == task]
        raw.pop("simulation_index", None)

        sub = Path(self.session_dir)
        raw_path = sub / "raw" / arm["name"] / f"run{run}" / f"{task}.results.json"
        traces_dir = sub / "traces" / arm["name"] / f"run{run}"
        raw_path.parent.mkdir(parents=True, exist_ok=True)
        traces_dir.mkdir(parents=True, exist_ok=True)
        raw_path.write_text(json.dumps(raw, indent=1))
        regrade_actions.regrade_results(raw_path)  # the action-args fix, whatever the harness has applied
        sim = json.load(open(raw_path))["simulations"][0]
        refs = export_traces.refs_for(task, sim["messages"], arm["name"] == "golden")
        trace = {"task_id": task, "refs": refs, "reward_info": sim["reward_info"],
                 "termination_reason": sim.get("termination_reason"),
                 "messages": [{k: m.get(k) for k in export_traces.KEEP if m.get(k) is not None} for m in sim["messages"]]}
        trace_path = traces_dir / f"{task}.json"
        trace_path.write_text(json.dumps(trace_store.strip_trace(trace), indent=1))
        playbook = env.get("MEMSTORE_PLAYBOOK_OUT")
        if playbook and os.path.exists(playbook):  # the raw results then refer to the stored playbook
            trace_store.add_prompt(Path(playbook).read_text(), **self._prompts[arm["name"]])
        trace_store.trim_raw(raw_path, traces_dir)
        shutil.rmtree(src.parent, ignore_errors=True)

        with open(os.path.join(R.ROOT, "data", "tau2-banking-knowledge", "tasks", f"{task}.json")) as f:
            required = set(json.load(f).get("required_documents") or [])
        sc = score.score_sim(sim, required) if required else {"kb_searches": None, "required_doc_recall": None}
        usage = [m.get("usage") or {} for m in sim["messages"] if m.get("role") == "assistant"]
        cost, basis = _cost(sim, model, customer)
        ri = sim["reward_info"]
        reward = ri.get("reward")
        grader = {"basis": ri.get("reward_basis"), "termination": sim.get("termination_reason"),
                  "regrade": "regrade_actions.py"}
        passed = float((reward or 0) >= 1)
        if NL in (ri.get("reward_basis") or []):
            pending = ((ri.get("info") or {}).get("nl") or {}).get("pending")
            if not pending:
                raise InfraError(f"tau2 judged {task}'s NL assertions in the run; they're judged after it")
            # graded on the rest of its basis; `python -m evals judge` multiplies the assertions' verdict in
            grader.update(pending=pending, reward_without_nl=reward)
            passed = reward = None
        attrs = {}
        if t2(arm) == "memstore_advice":   # which of memstore's situations the task's advice came from
            text = open(os.path.join(env["MEMSTORE_ADVICE_DIR"], f"{task}.md")).read()
            attrs = {"advice_situation": situation(text),
                     "advice_sha256": json.loads(env["MEMSTORE_ADVICE_SHA256S"]).get(f"{task}.md")}
        elif env.get("OPENVIKING_ADVICE_DIR"):   # the experiences OpenViking chose for the task (served.json)
            attrs = {"advice_sha256": json.loads(env["OPENVIKING_ADVICE_SHA256S"]).get(f"{task}.md")}
        return {**({"attrs": attrs} if attrs else {}),
                "metrics": {"pass": passed, "reward": reward, "kb_searches": sc["kb_searches"],
                            "required_doc_recall": sc["required_doc_recall"]},
                "grader": grader,
                "cost_usd": cost,
                "tokens_in": sum(u.get("prompt_tokens") or 0 for u in usage) or None,
                "tokens_out": sum(u.get("completion_tokens") or 0 for u in usage) or None,
                "steps": sum(1 for m in sim["messages"] if m.get("role") == "assistant") or None,
                "latency_s": sim.get("duration"), "trace": R.rel(trace_path),
                "setup": {k: v for k, v in s.items() if k != "env"} | {"effort_env": s["env"].get("CODEX_REASONING_EFFORT"),
                                                                        "cost_basis": basis}
                         | ({"cost_parts": parts} if (parts := cost_parts(sim, model, customer)) else {})}


def combine(reward_info, nl):
    """tau2's reward with `nl` as the NL assertions' part, as evaluator.evaluate_simulation combines them: the product
    of each group of parts the task's reward_basis names. The other parts are the run's, in its reward_breakdown (the
    database's, and the actions' after the action-args regrade). Returns (reward, reward_breakdown)."""
    basis = set(reward_info.get("reward_basis") or [])
    parts = {k: v for k, v in (reward_info.get("reward_breakdown") or {}).items() if k != NL}
    if NL in basis:
        parts[NL] = nl
    reward = 1.0
    for group in GROUPS:
        if basis & set(group):
            for k in group:
                reward *= parts.get(k, 1.0)
    return reward, parts


def judge_env():
    """The environment of the NL judge's process: no API key but OpenRouter's, and litellm's price list read from its
    package rather than fetched from GitHub."""
    from evals.adapters import openrouter_only
    return openrouter_only({**os.environ, "PATH": f"{os.environ.get('PATH', '')}:{CODEX_BIN}",
                            "LITELLM_LOCAL_MODEL_COST_MAP": "True"})


def judge_conversations(convs, python, model, effort="high", workers=8):
    """{key: verdict} for {key: (task, messages)}: tau2's NL-assertion judge on each conversation, its one model call
    made by `codex exec -m <model>` (drivers/tau2_nl_judge.py, run with `python`, a tau2 checkout's). A verdict is
    {reward_info (tau2's NL RewardInfo), usage, judge, effort, tau2_model, call_name, not_applied}, or {error}."""
    reqs = "".join(json.dumps({"key": k, "task": t, "messages": m}) + "\n" for k, (t, m) in convs.items())
    p = subprocess.run([str(python), NL_JUDGE, "--model", model, "--effort", effort, "-j", str(workers)],
                       input=reqs, capture_output=True, text=True, env=judge_env())
    verdicts = {}
    for line in p.stdout.splitlines():
        try:
            v = json.loads(line)
        except ValueError:
            continue
        if isinstance(v, dict) and v.get("key") in convs:
            verdicts[v["key"]] = v
    if not verdicts:
        raise SystemExit(f"the NL judge returned nothing (exit {p.returncode}): {p.stderr.strip()[-800:]}")
    return verdicts


def apply_verdict(reward_info, v):
    """Put a verdict into a simulation's reward_info, in place: its assertions' checks, and the reward combined as tau2
    combines its reward_basis. Returns the NL part."""
    nl = v["reward_info"]["reward"]
    reward, breakdown = combine(reward_info, nl)
    reward_info.update(reward=reward, reward_breakdown=breakdown, nl_assertions=v["reward_info"].get("nl_assertions") or [])
    reward_info["info"] = {**(reward_info.get("info") or {}), "nl": {"judge": v["judge"], "effort": v.get("effort")}}
    return nl


def usage_of(v):
    u = v.get("usage") or {}
    return {k: u[k] for k in ("input_tokens", "cached_input_tokens", "output_tokens", "reasoning_output_tokens")
            if u.get(k) is not None}


def judge_session(bench, session, workers=8, model=None, redo=False, out=print):
    """Judge a session's natural-language assertions on this machine through Codex, and rewrite its rows: every pending
    conversation, and with `redo` every conversation whose task's reward_basis names NL_ASSERTION, however it was judged.

    Each conversation is the run's own, restored exactly from its raw results and trace (trace_store.load_raw), judged
    by tau2's NLAssertionsEvaluator with its one model call made by `codex exec` (judge_conversations). The verdict
    goes into the trace's reward_info, the reward is combined as tau2 combines it (`combine`), and the judge's output,
    usage and what it replaced go beside the raw results (<task>.nl_judge.json). Codex on a ChatGPT sign-in is
    flat-rate: the judge's cost is 0, its tokens its usage. The raw results stay as the run wrote them."""
    import collections
    from evals import session as SS
    *_, trace_store = _tools()
    j = bench.get("judge") or {}
    model = model or j["model"]
    effort = j.get("reasoning_effort", "high")
    sdir = SS.session_dir(bench["name"], session)
    rows = collections.defaultdict(list)
    for r in R.load(bench["name"], session):
        r.pop("_group", None)
        rows[r["arm"]].append(r)
    if not rows:
        raise SystemExit(f"no rows in {R.rel(sdir)}")
    pinned = next((m.get("harness", {}).get("nl_assertions_llm") for _, m in SS.manifests(bench["name"], session)), None)
    todo = {}
    for r in (r for rs in rows.values() for r in rs):
        g = r.get("grader") or {}
        if g.get("pending") or (redo and NL in (g.get("basis") or []) and r.get("trace")):
            raw = os.path.join(sdir, "raw", r["arm"], f"run{r['run']}", f"{r['task']}.results.json")
            todo[f"{r['arm']}|{r['run']}|{r['task']}"] = (r, raw)
    if not todo:
        out(f"{bench['name']} · {session}: no conversations to judge")
        return {}
    convs = {}
    for key, (r, raw) in todo.items():
        run = trace_store.load_raw(raw)
        sim = next(s for s in run["simulations"] if s["task_id"] == r["task"])
        convs[key] = (next(t for t in run["tasks"] if t["id"] == r["task"]), sim["messages"])
    out(f"judging {len(convs)} conversations' NL assertions with codex:{model}, {workers} at a time")
    verdicts = judge_conversations(convs, Tau2(bench, sdir).harness / ".venv/bin/python", model, effort, workers)
    judged = changed = 0
    for key, (r, raw) in todo.items():
        v = verdicts.get(key) or {"error": "no verdict"}
        if v.get("error"):
            out(f"  {key}: {v['error']}")
            continue
        tpath = os.path.join(R.ROOT, r["trace"])
        with open(tpath) as f:
            trace = json.load(f)
        ri = trace["reward_info"]
        g = r.get("grader") or {}
        before = {"judge": g.get("judge") or g.get("pending") or f"in the run: {pinned or 'tau2 default'}",
                  "nl_assertions": ri.get("nl_assertions"), "reward": ri.get("reward"),
                  "pass": r["metrics"].get("pass")}
        nl = apply_verdict(ri, v)
        reward, checks = ri["reward"], ri["nl_assertions"]
        with open(tpath, "w") as f:
            f.write(json.dumps(trace, indent=1))
        side = raw[:-len(".results.json")] + ".nl_judge.json"
        with open(side, "w") as f:
            json.dump({"judge": v["judge"], "effort": v.get("effort"), "replaces": v.get("tau2_model"),
                       "call_name": v.get("call_name"), "not_applied": v.get("not_applied"),
                       "nl_assertions": checks, "nl_reward": nl, "reward": reward, "usage": v.get("usage") or {},
                       "cost_usd": 0.0, "before": before}, f, indent=1)
            f.write("\n")
        r["metrics"] = {**r["metrics"], "pass": float(reward >= 1), "reward": reward}
        r["grader"] = {**{k: x for k, x in g.items() if k not in ("pending", "reward_without_nl")},
                       "judge": v["judge"], "nl_reward": nl,
                       "nl_assertions": [{"assertion": c.get("nl_assertion"), "met": c.get("met"),
                                          "justification": c.get("justification")} for c in checks],
                       "usage": usage_of(v), "cost_usd": 0.0, "ref": R.rel(side)}
        judged += 1
        changed += before["pass"] is not None and before["pass"] != r["metrics"]["pass"]
    for arm in sorted({r["arm"] for r, _ in todo.values()}):
        R.write(rows[arm], bench["name"], session, arm)
    out(f"  {judged} of {len(todo)} judged" + (f"; {changed} changed pass" if changed else ""))
    return verdicts
