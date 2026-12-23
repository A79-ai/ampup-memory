"""Codex on two engine pods: the flows a production deployment's Codex users go through, where one conversation's
calls land on either of two engines sharing one catalog.

    tools/dev/harness-e2e/check.sh codex-pods [--keep]

The deployment is check.py's (operator setup, two people signed in with `join`), with two engines on one REST
catalog behind a round-robin proxy at the URL the people joined. The catalog is the Iceberg REST fixture and MinIO
(catalog.yml, the images of crates/memstore/tests/fixtures/rest-catalog), started empty for the run with docker
compose and removed after it: it needs docker. Each engine holds its session rows for a while before it commits them, as in
production, so a call that reaches the other engine sees an older copy of the session.

Each flow either picks the engine for each call (so the cross-engine case happens every run) or goes through the
installed Codex hooks and the proxy:

- end on the other engine 0.5, 3 and 10 s after the start: one session each, ended by the agent;
- a session ended on the other engine, then resumed and discarded: one session, ended by the agent (as on one
  engine, where the discard comes after the end);
- a session opened and ended with nothing asked, or discarded, beside the copy a step made of it on the other engine:
  neither row is listed, within the sweep's time and not the idle limit's;
- a session ended on the other engine, then resumed (the client sends the ended session as `after`): a new session,
  and the agent's call naming the ended one (its id is in the resumed conversation) reaches it, not refused;
- a task then three `resume`s, through the hooks: one session per turn, none refused as ended;
- a first message that mentions a plugin (`[@Browser](plugin://...)`): the session is named `@Browser ...`;
- hooks untrusted, so only the agent's MCP calls (with Codex's thread metadata) come: one session per conversation.

No engine logs a panic, an error or a refused call on the way.
"""

import itertools
import json
import os
import re
import shutil
import subprocess
import threading
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import adapters
import check
from traces import TRACES

CATALOG = Path(__file__).resolve().parent / "catalog.yml"
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
# How long an engine holds session rows before it commits them (production's 60 s), and how stale its reads may be
# (the hard limit shortened from 60 s, so a session joins its ended copy within two minutes, not three).
FLUSH_SECS, MAX_STALE_MS, HARD_STALE_MS = 60, 1000, 5000
# Production's idle time: a session left open must not be tidied up by the idle sweep inside the run.
IDLE_SECS = 1800


def compose(project, env, *args, timeout=600):
    return subprocess.run(["docker", "compose", "-p", project, "-f", str(CATALOG), *args], env=env,
                          capture_output=True, text=True, timeout=timeout)


class Pods(check.Sandbox):
    """check.py's deployment, its engine two processes on one REST catalog behind a round-robin proxy."""

    def __init__(self, bindir, keep):
        super().__init__("codex-pods", bindir, keep)
        run = uuid.uuid4().hex[:8]
        self.org = f"acme{run}"
        self.run = run
        self.pods = [check.free_port(), check.free_port()]
        self.logs = [self.root / f"serve-{p}.log" for p in self.pods]
        self.project = f"harness-pods-{run}"
        self.catalog_env = dict(os.environ, PODS_S3_PORT=str(check.free_port()), PODS_REST_PORT=str(check.free_port()))
        self.rest = f"http://127.0.0.1:{self.catalog_env['PODS_REST_PORT']}"
        self.s3 = f"http://127.0.0.1:{self.catalog_env['PODS_S3_PORT']}"
        self.catalog_up = False

    def start_catalog(self):
        """An empty REST catalog and object store for this run."""
        if not shutil.which("docker"):
            raise RuntimeError("no docker to start the engines' catalog (catalog.yml)")
        self.catalog_up = True
        r = compose(self.project, self.catalog_env, "up", "-d", "--wait")
        if r.returncode != 0 or not check.http_ok(self.rest + "/v1/config"):
            raise RuntimeError(f"the catalog (catalog.yml) didn't start: {(r.stdout + r.stderr)[-400:]}")

    def launch_engine(self, env):
        env = dict(env)
        env.update(
            AMPUP_MEMORY_PLATFORM="rest", AMPUP_MEMORY_REST_URI=self.rest, AMPUP_MEMORY_WAREHOUSE="s3://memstore/warehouse",
            AMPUP_MEMORY_REST_PROPS=f"s3.endpoint={self.s3};s3.access-key-id=admin;s3.secret-access-key=password;"
                                    "s3.region=us-east-1;s3.path-style-access=true",
            AMPUP_MEMORY_INDEX_URI=f"s3://memstore/index/pods-{self.run}", AWS_ACCESS_KEY_ID="admin",
            AWS_SECRET_ACCESS_KEY="password", AWS_REGION="us-east-1", AWS_ENDPOINT=self.s3, AWS_ALLOW_HTTP="true",
            AMPUP_MEMORY_SESSION_FLUSH_SECS=str(FLUSH_SECS), AMPUP_MEMORY_SESSION_IDLE_SECS=str(IDLE_SECS),
            AMPUP_MEMORY_MAX_STALENESS_MS=str(MAX_STALE_MS),
            AMPUP_MEMORY_TEST=";".join(v for v in (env.get("AMPUP_MEMORY_TEST"), f"hard_staleness_ms={HARD_STALE_MS}") if v),
        )
        # One after the other: on an empty catalog, the first creates the tables both use, as a deployment's first
        # pod did long before its second.
        for port, log in zip(self.pods, self.logs):
            self.procs.append(subprocess.Popen([str(self.bindir / "ampup-memory"), "serve", "org", str(port)],
                                               env=env, stdout=open(log, "w"), stderr=subprocess.STDOUT))
            check.wait_for(f"the engine on {port}", lambda p=port: check.http_ok(f"http://127.0.0.1:{p}/ready"), 180)
        self.serve_log = self.logs[0]
        self.proxy = proxy(self.port, self.pods, self.root / "proxy.jsonl")

    def after_flush(self):
        """Returns right after engine 0 commits what it holds: a session opened on it now stays its alone (the other
        engine can't read it) for most of a flush interval, so an end the other engine gets in that time makes a copy,
        every run. Seen from outside: a session opened on engine 0 comes to be listed by engine 1."""
        probe = self.open_session(0, "Check the flush")

        def listed():
            req = urllib.request.Request(
                f"http://127.0.0.1:{self.pods[1]}/admin",
                json.dumps({"op": "activity", "org": self.org, "since_secs": 3600, "limit": 500}).encode(),
                {"content-type": "application/json", "authorization": f"Bearer {self.op_key}"})
            return any(e["id"] == probe for e in json.loads(urllib.request.urlopen(req, timeout=60).read())
                       .get("entries", []))
        check.wait_for("engine 0 to commit its held rows", listed, FLUSH_SECS + 30, 0.25)
        self.tool(0, "end_session", {"session_id": probe, "harness": "codex", "discard": True})

    def stop(self):
        if getattr(self, "proxy", None):
            self.proxy.shutdown()
        super().stop()
        if self.catalog_up:
            compose(self.project, self.catalog_env, "down", "-v", "--remove-orphans", timeout=120)

    # --- calls to one engine ---------------------------------------------------------------------------------

    def tool(self, pod, name, args, hook=True, thread=None, turn=None):
        """One tool call to engine `pod` (0 or 1) as the signed-in person: the hooks' endpoint, or the agent's
        (`/mcp`, with the thread and turn Codex names in each call's `_meta`). Its answer's text."""
        params = {"name": name, "arguments": args}
        if thread:
            params["_meta"] = {"x-codex-turn-metadata": {"thread_id": thread, "turn_id": turn or uuid.uuid4().hex}}
        path = "/mcp/hook" if hook else f"/mcp?org={self.org}&hooks=sessions"
        ua = "memstore-hook/0.1.0" if hook else "codex-mcp-client/0.179.0"
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.pods[pod]}{path}",
            json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params}).encode(),
            {"content-type": "application/json", "accept": "application/json, text/event-stream", "user-agent": ua,
             "authorization": f"Bearer {self.tokens[self.person]}"})
        try:
            t = urllib.request.urlopen(req, timeout=120).read().decode()
        except urllib.error.HTTPError as e:
            return f"HTTP {e.code}: {e.read()[:300]!r}"
        if "data:" in t:
            t = [line[5:] for line in t.splitlines() if line.startswith("data:")][-1]
        r = json.loads(t)
        return ((r.get("result") or {}).get("content") or [{}])[0].get("text", "") or json.dumps(r.get("error"))

    def open_session(self, pod, context, thread=None, after=None):
        args = {"harness": "codex", "thread": thread or str(uuid.uuid4()), "context": context}
        if after:
            # What the client sends at a resume: the session it last ended in this conversation.
            args["after"] = after
        t = self.tool(pod, "start_session", args)
        m = UUID.search(t)
        if not m:
            raise RuntimeError(f"start_session on engine {pod} opened no session: {t[:300]}")
        return m.group(0)

    def rows(self):
        """Every session either engine lists (Studio's activity), by id: what the person and their admin see."""
        out = {}
        for port in self.pods:
            req = urllib.request.Request(
                f"http://127.0.0.1:{port}/admin",
                json.dumps({"op": "activity", "org": self.org, "since_secs": 86400, "limit": 500}).encode(),
                {"content-type": "application/json", "authorization": f"Bearer {self.op_key}"})
            for e in json.loads(urllib.request.urlopen(req, timeout=60).read()).get("entries", []):
                out[e["id"]] = e
        return out


def proxy(port, pods, log):
    """A round-robin proxy at `port` over the engines, as a load balancer spreads a deployment's calls. While its
    `pin` names one engine, every call goes there: the operator's setup and each person's sign-in, which come before
    the flows and aren't what they check."""
    rr, lock, out = itertools.cycle(pods), threading.Lock(), open(log, "a")

    class H(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format, *args):
            pass

        def go(self, method):
            n = int(self.headers.get("content-length") or 0)
            body = self.rfile.read(n) if n else None
            with lock:
                to = srv.pin or next(rr)
            h = {k: v for k, v in self.headers.items() if k.lower() not in ("host", "content-length", "connection")}
            req = urllib.request.Request(f"http://127.0.0.1:{to}{self.path}", body, h, method=method)
            try:
                resp = urllib.request.urlopen(req, timeout=300)
                code, data, rh = resp.status, resp.read(), resp.headers
            except urllib.error.HTTPError as e:
                code, data, rh = e.code, e.read(), e.headers
            except Exception as e:  # noqa: BLE001
                code, data, rh = 502, str(e).encode(), {}
            # Each session call as the engine saw it (tool, the ids it named, the one it answered), to trace a flow
            # across engines when a check fails.
            call = None
            if self.path.startswith("/mcp") and body:
                try:
                    p = json.loads(body).get("params") or {}
                    a = p.get("arguments") or {}
                    call = {"tool": p.get("name"), "args": sorted(a), "ctx": str(a.get("context", ""))[:30],
                            **{k: a[k] for k in ("session_id", "after", "thread", "discard") if k in a},
                            "got": sorted(set(re.findall(rb"[0-9a-f]{8}-[0-9a-f-]{27}(?:\.[0-9a-f]{12})?",
                                                         data[:4000])))[:3]}
                    call["got"] = [g.decode() for g in call["got"]]
                except (ValueError, AttributeError):
                    pass
            with lock:
                out.write(json.dumps({"t": round(time.time(), 2), "port": to, "m": method,
                                      "path": self.path.split("?")[0], "code": code, "call": call,
                                      "resp": data[:300].decode("utf-8", "replace") if code >= 400 else None}) + "\n")
                out.flush()
            self.send_response(code)
            for k, v in (rh.items() if rh else []):
                if k.lower() not in ("transfer-encoding", "connection", "content-length"):
                    self.send_header(k, v)
            self.send_header("content-length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            self.go("GET")

        def do_POST(self):
            self.go("POST")

        def do_DELETE(self):
            self.go("DELETE")

    srv = ThreadingHTTPServer(("127.0.0.1", port), H)
    srv.pin = pods[0]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


def mine(rows, sid):
    """The rows of session `sid`: the session and any copy of it (`<sid>.<hash>`)."""
    return {k: v for k, v in rows.items() if k == sid or k.startswith(sid + ".")}


def ended(rows):
    return sorted(str((v.get("session") or {}).get("ended_by")) for v in rows.values())


def flows(sb, fails):
    """Starts every flow, waits for what each must come to, and checks it."""
    name = "codex-pods"
    print("  end on the other engine; discard; the agent after an end; a plugin mention; hookless", flush=True)

    # Everything below starts right after engine 0 commits, and is opened on it: none of it is on the catalog before
    # the other engine's calls, so each end there makes a copy, as it does for a session a minute old in production.
    sb.after_flush()

    # The end lands on the other engine at once, a little later, and after the first engine's rows were committed.
    split = {}

    def endsplit(d):
        sid = sb.open_session(0, f"Fix the flaky billing test, case {d}")
        time.sleep(d)
        e = sb.tool(1, "end_session", {"session_id": sid, "harness": "codex", "outcome": "done",
                                       "task": f"Fix the flaky billing test, case {d}"})
        fails.check("has ended" not in e, f"{name}: end {d}s after the start, on the other engine, was refused: {e}")
        split[d] = sid
    ts = [threading.Thread(target=endsplit, args=(d,)) for d in (0.5, 3, 10)]
    [t.start() for t in ts]

    # Ended by the agent on one engine, then resumed and discarded on the other: nothing to list.
    th = str(uuid.uuid4())
    discarded = sb.open_session(0, "What is the latest commit message?", th)
    sb.tool(0, "get_advice", {"session_id": discarded, "harness": "codex", "question": "What is the latest commit "
                              "message?", "conversation_so_far": "User: What is the latest commit message?\n"
                              "Codex: init", "event": {"kind": "stop"}})
    time.sleep(2)
    sb.tool(1, "end_session", {"session_id": discarded, "harness": "codex", "outcome": "init",
                               "task": "What is the latest commit message?"})
    time.sleep(1)
    sb.open_session(0, "", th)
    sb.tool(0, "end_session", {"session_id": discarded, "harness": "codex", "discard": True})

    # Opened with nothing asked and ended at once, or discarded (a run that kept no transcript), after a step of the
    # harness's own ("-", as the hooks send one) opened a copy on the other engine: neither row stays listed. The one
    # whose copy was asked something keeps that copy, which shows the steps do open copies.
    blank = {}
    for how, q, end in (("ended", "-", {}), ("discarded", "-", {"discard": True}),
                        ("asked", "Fix the billing export", {"discard": True})):
        blank[how] = sb.open_session(0, "")
        sb.tool(1, "get_advice", {"session_id": blank[how], "harness": "codex", "question": q})
        sb.tool(0, "end_session", {"session_id": blank[how], "harness": "codex", **end})
    asked = blank.pop("asked")

    # The hooks end a session on one engine; the agent, still in the conversation, calls with its thread on both.
    th = str(uuid.uuid4())
    after = sb.open_session(0, "Write notes.md", th)
    sb.tool(0, "get_advice", {"session_id": after, "harness": "codex", "question": "Write notes.md",
                              "conversation_so_far": "User: Write notes.md\nCodex: done", "event": {"kind": "stop"}})
    time.sleep(2)
    sb.tool(1, "end_session", {"session_id": after, "harness": "codex", "outcome": "done", "task": "Write notes.md",
                               "transcript": "User: Write notes.md\nCodex: done"})
    time.sleep(1)
    resumed = sb.open_session(0, "What is the latest commit message?", th, after=after)
    fails.check(resumed != after, f"{name}: a resume after the end on the other engine reopened the ended session")
    # The engine that opened both reads them both: the call goes to the resumed one. (The other engine can read
    # neither until the next commit, so for that minute it can't redirect a call by the old id.)
    a = sb.tool(0, "get_advice", {"session_id": after, "question": "What is the latest commit message?"},
                hook=False, thread=th)
    fails.check("has ended" not in a, f"{name}: after a resume, the agent's call naming the ended session was "
                                      f"refused: {a[:200]}")

    # A first message that mentions a plugin, as Codex writes it.
    mention = sb.open_session(0, "[@Browser](plugin://browser@openai-curated) Write a file notes.md listing three tips")
    sb.tool(1, "end_session", {"session_id": mention, "harness": "codex", "outcome": "done",
                               "task": "[@Browser](plugin://browser@openai-curated) Write a file notes.md listing "
                                       "three tips"})

    # Hooks untrusted: only the agent's calls, each naming its thread, spread over both engines.
    hookless = [str(uuid.uuid4()), str(uuid.uuid4())]
    for i, th in enumerate(hookless):
        for turn, q in enumerate((f"Summarise the open pull requests ({i})", f"Which of them touch billing? ({i})")):
            sb.tool((i + turn) % 2, "get_advice", {"question": q}, hook=False, thread=th, turn=f"t{turn}")
    [t.join() for t in ts]

    # Each must come to its one row: the engines commit what they hold, and the sweep joins a session to the copy
    # its end made on the other engine once both are read everywhere.
    def settled():
        r = sb.rows()
        one = lambda s: len(mine(r, s)) == 1 and ended(mine(r, s)) == ["agent"]
        ok = all(one(s) for s in [*split.values(), discarded, after, mention]) \
            and len(mine(r, resumed)) == 1 and not any(mine(r, s) for s in blank.values()) \
            and mine(r, asked)
        return r if ok else None
    try:
        rows = check.wait_for("each session to come to one row", settled, 300, 5)
    except TimeoutError:
        rows = sb.rows()
    for d, sid in sorted(split.items()):
        m = mine(rows, sid)
        fails.check(len(m) == 1 and ended(m) == ["agent"],
                    f"{name}: ended {d}s after its start on the other engine, the session should be one row ended "
                    f"by the agent; got {len(m)}: {ended(m)}")
    m = mine(rows, discarded)
    fails.check(len(m) == 1 and ended(m) == ["agent"],
                f"{name}: a session ended on the other engine, then resumed and discarded, should be one row ended by "
                f"the agent; got {len(m)}: {ended(m)}")
    for how, sid in blank.items():
        m = mine(rows, sid)
        fails.check(not m, f"{name}: a session {how} with nothing asked, and its copy on the other engine, should not "
                           f"be listed; got {sorted(m)}: {ended(m)}")
    q = [str(v.get("question") or "") for v in mine(rows, asked).values()]
    fails.check(q == ["Fix the billing export"], f"{name}: a discarded session's copy that was asked something should "
                                                 f"stay listed; got {q}")
    m = mine(rows, after)
    lookups = [len((v.get("session") or {}).get("lookups") or []) for v in m.values()]
    fails.check(len(m) == 1 and ended(m) == ["agent"] and lookups and lookups[0] >= 1,
                f"{name}: a session ended on the other engine should be one row ended by the agent holding its "
                f"lookup; got {len(m)} rows, ended {ended(m)}, lookups {lookups}")
    m = mine(rows, resumed)
    lookups = [len((v.get("session") or {}).get("lookups") or []) for v in m.values()]
    fails.check(len(m) == 1 and lookups and lookups[0] >= 1,
                f"{name}: the resumed session should be one row holding the agent's lookup; got {len(m)} rows, "
                f"lookups {lookups}")
    m = mine(rows, mention)
    q = [str(v.get("question") or "") for v in m.values()]
    fails.check(len(m) == 1 and q and q[0].startswith("@Browser Write a file") and "plugin://" not in q[0],
                f"{name}: a first message mentioning a plugin should name the session '@Browser Write a file ...'; "
                f"got {q}")
    for th in hookless:
        m = {k: v for k, v in rows.items() if (v.get("session") or {}).get("thread") == th}
        fails.check(len(m) == 1,
                    f"{name}: a conversation with no hooks should be one session; got {sorted(m)}")


def resumes(sb, fails):
    """A task, then three `codex exec resume --last` right after it, through the installed hooks and the proxy."""
    name = "codex-pods"
    print("  a task and three resumes, through the hooks", flush=True)
    ad = adapters.ADAPTERS["codex"]
    hooks = ad.install(sb)
    if not fails.check(hooks, f"{name}: the install wired no hooks"):
        return
    trace = next(t for t in TRACES if t["topic"] == "billing-tests")
    sid = ad.replay(sb, hooks, trace, rate=False)
    sb.settle(30)  # the task's end, finished in the background, before the first resume (as for each resume below)
    tp = next(sb.home.glob(f".codex/sessions/**/rollout-*-{sid}.jsonl"))
    cwd = sb.root / "src" / trace["repo"]
    base = {"session_id": sid, "transcript_path": str(tp), "cwd": str(cwd), "model": "gpt-5-codex"}
    asks = ["What is the latest commit message in this repo?", "Add a function mul(a, b) to calc.py.",
            "How many lines does calc.py have now?"]
    for ask in asks:
        began, turn = time.time(), uuid.uuid4().hex

        def write(*items):
            with open(tp, "a") as f:
                for kind, payload in items:
                    f.write(json.dumps({"timestamp": adapters.stamp(adapters.T0), "type": kind, "payload": payload})
                            + "\n")
        marker = sb.marks() / f"ended-{sid}"
        print(f"    resume {ask[:30]!r}: ended marker {marker.read_text().strip()[:40] if marker.exists() else None}",
              flush=True)
        # As Codex runs it: the resumed conversation starts (its hook before the turn is written), then the turn.
        got = [r["stdout"] for r in ad.fire(sb, hooks, "SessionStart", dict(base, source="resume"), cwd)]
        write(("event_msg", {"type": "task_started", "turn_id": turn}),
              ("response_item", {"type": "message", "role": "user", "content": [{"type": "input_text", "text": ask}]}),
              ("event_msg", {"type": "user_message", "message": ask}))
        got += [r["stdout"] for r in ad.fire(sb, hooks, "UserPromptSubmit", dict(base, prompt=ask, turn_id=turn), cwd)]
        print("      session", sorted(set(re.findall(r"AmpUp Memory session: ([0-9a-f-]{36})", "".join(got)))),
              flush=True)
        write(("response_item", {"type": "message", "role": "assistant",
                                 "content": [{"type": "output_text", "text": "Done."}]}),
              ("event_msg", {"type": "task_complete", "turn_id": turn, "last_agent_message": "Done."}))
        ad.fire(sb, hooks, "Stop", dict(base, turn_id=turn, stop_hook_active=False, last_assistant_message="Done."),
                cwd)
        adapters.idle(sb, began)
        ad.fire(sb, hooks, "SessionEnd", dict(base, reason="exit"), cwd)
        # The end hook finishes in the background; the next `resume` starts after it, as a person's next command
        # does (Codex takes seconds to start).
        sb.settle(30)
    sb.settle(60)
    # The sessions the hooks handed the agent, turn by turn: four turns are four sessions, each one row in the end,
    # ended (none left open beside a copy, none merged into the turn before).
    opened = []
    for r in sb.hook_runs:
        for sid in re.findall(r"AmpUp Memory session: ([0-9a-f-]{36})", r["stdout"]):
            if sid not in opened:
                opened.append(sid)

    def settled():
        r = sb.rows()
        return r if all(len(mine(r, s)) == 1 and ended(mine(r, s)) != ["None"] for s in opened) else None
    try:
        rows = check.wait_for("each turn's session to come to one ended row", settled, 180, 3)
    except TimeoutError:
        rows = sb.rows()
    fails.check(len(opened) == 4, f"{name}: a task and three resumes should be four sessions, one per turn; the hooks "
                                  f"opened {len(opened)}: {opened}")
    for sid in opened:
        m = mine(rows, sid)
        fails.check(len(m) == 1 and ended(m) != ["None"],
                    f"{name}: turn session {sid} should be one ended row; got {len(m)}: {ended(m)}")
    # Each named by its own first ask, whichever engine the ask, the steps and the end reached.
    named = [str(v.get("question") or "") for sid in opened for v in mine(rows, sid).values()]
    first = next(s[1] for s in trace["steps"] if s[0] == "user")
    fails.check(named == [first] + asks, f"{name}: each turn's session should be named by its ask; got {named}")
    for r in sb.hook_runs:
        fails.check(r["code"] == 0, f"{name}: hook `{r['cmd']}` exited {r['code']}: {r['stderr'][-300:]}")


def run(bindir, keep):
    fails = check.Failures()
    name = "codex-pods"
    sb = Pods(bindir, keep)
    print(f"== {name}  ({sb.root})", flush=True)
    try:
        sb.start_catalog()
        sb.start()
        sb.proxy.pin = None
        flows(sb, fails)
        resumes(sb, fails)
        for log in sb.logs:
            sb.serve_log = log
            for line in log.read_text(errors="replace").splitlines():
                if "has ended" in line:
                    fails.check(False, f"{name}: {log.name}: a call was refused as ended: {line.strip()[:300]}")
            errs = check.errors_in_serve_log(sb)
            # A resume's start names the session the client ended (`after`); an engine that can't read it yet refuses
            # it, and the client starts again without it (a fresh session either way). That refusal is logged three
            # times (the tool's failure, the advice call's and the MCP call's outcome): expected, once per refusal.
            refused = sum("(after names one in the same thread)" in e for e in errs)
            allow = {"via=mcp:start_session session=- moment=start outcome=error": refused,
                     "tool=start_session outcome=tool-error": refused}
            for e in errs:
                if "(after names one in the same thread)" in e:
                    continue
                k = next((k for k in allow if k in e and allow[k] > 0), None)
                if k:
                    allow[k] -= 1
                    continue
                # An empty catalog's first start creates its tables, a few at once, and the REST fixture answers some
                # of those 500 until the namespace is there: retried, and never seen on a catalog in use.
                if "catalog unavailable at start, retrying" in e:
                    continue
                # The REST fixture (one small container for both engines) drops a connection now and then under the
                # two engines' load; a background refresh is redone on its next round.
                if "background refresh of" in e and "error sending request" in e:
                    continue
                fails.check(False, f"{name}: {log.name}: {e}")
    except Exception as e:  # noqa: BLE001
        fails.check(False, f"{name}: {type(e).__name__}: {e}")
    finally:
        sb.stop()
    print(f"  {'ok' if not fails else f'{len(fails)} failure(s)'}", flush=True)
    return fails
