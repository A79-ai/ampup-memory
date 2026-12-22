#!/usr/bin/env python3
"""The basic flow, per agent harness: the plugin installed, ten sessions ingested through its hooks, and advice
learned from them reaching later prompts, with no hook or engine error on the way.

    tools/dev/harness-e2e/check.sh [harness ...]      # default: every harness in adapters.ADAPTERS

For each harness, in a sandbox of its own (HOME, TMPDIR, XDG dirs, each person's client config: nothing of this
machine's sign-in or agents is read or written), it:

1. starts a stub model (stub.py), a mock sign-in provider (byoc-signin/mock_idp.py) and the engine as a team's
   deployment runs it (`serve org`, token identity, org `acme`); the operator sets the org up, and two members of one
   team sign in with `ampup-memory-client join`, as plugin users do;
2. installs the plugin the way that harness gets it (adapters.py) and reads the hook commands back out of what was
   installed, so an install that wires the wrong command fails here;
3. replays the ten sessions of traces.py through those commands, as each person in turn, with that harness's stdin and
   transcript format, sub-agents included, each rated as that harness lets a person rate it;
4. checks the engine lists exactly the ten sessions (each person reading their own), and waits for advice to be
   learned from them (the background rounds sped up to seconds);
5. opens five new sessions, one per query, and checks that each of the four on a kind of task the sessions showed gets
   that kind's advice and no other, where that harness hands it to the agent, and that the fifth gets none.

Every hook must exit 0 within its harness's timeout, write nothing to stderr, print nothing or that harness's JSON,
and leave no error in the hooks' logs; the engine's log must hold no panic or error. Exits non-zero naming each
failure.
"""

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import adapters  # noqa: E402
from traces import CLOSING, QUERIES, TOPICS, TRACES  # noqa: E402

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
SIGNIN = REPO / "tools/dev/byoc-signin"
# The people whose sessions are replayed, each signed in as themselves (mock_idp.py's personas): two members of one
# team, as a team note needs runs of at least two people.
PEOPLE = {"eng1@example.com": "eng", "dana@example.org": "dom"}
PEOPLE_ORDER = list(PEOPLE)


def access_token(path):
    """The access token in a client's credentials.json (its one sign-in)."""
    def find(o):
        if isinstance(o, dict):
            for k, v in o.items():
                if k == "access_token" and isinstance(v, str):
                    return v
                f = find(v)
                if f:
                    return f
        return None
    t = find(json.loads(Path(path).read_text()))
    if not t:
        raise RuntimeError(f"no access token in {path}")
    return t


def http_ok(url):
    try:
        urllib.request.urlopen(url, timeout=5).read()
        return True
    except Exception:
        return False


ADVICE_LEAD = "Advice from the team memory (AmpUp Memory)"
SESSION_LINE = "AmpUp Memory session:"


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_for(what, ok, timeout, every=0.5):
    end = time.time() + timeout
    while time.time() < end:
        v = ok()
        if v:
            return v
        time.sleep(every)
    raise TimeoutError(f"timed out after {timeout}s waiting for {what}")


class Failures(list):
    def check(self, cond, msg):
        if not cond:
            self.append(msg)
            print(f"    FAIL {msg}", flush=True)
        return cond


class Sandbox:
    """One harness's run: its own home, server, stub model and hook environment."""

    def __init__(self, harness, bindir, keep, personal=False):
        self.harness = harness
        # Personal mode: one person's own engine, `serve --local` (no sign-in; every caller is its one caller).
        self.personal = personal
        # Absolute: the hooks run from each session's own folder, where a relative path names nothing.
        self.bindir = Path(bindir).resolve()
        self.root = Path(tempfile.mkdtemp(prefix=f"harness-e2e-{harness}-"))
        self.keep = keep
        self.home = self.root / "home"
        self.tmp = self.root / "tmp"
        self.store = self.root / "store"
        for d in (self.home, self.tmp, self.home / ".config", self.home / ".cache"):
            d.mkdir(parents=True, exist_ok=True)
        self.procs = []
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.hook_runs = []
        self.long_lived = set()
        # The org the engine serves. A run on a shared catalog (pods.py) names one of its own.
        self.org = "acme"

    # --- processes ---------------------------------------------------------------------------------------------

    def base_env(self):
        # No model key of this machine's either: with OPENAI_API_KEY set the engine embeds through OpenAI instead of
        # the local model, so the run would send the traces out and test another search than a runner's.
        env = {k: v for k, v in os.environ.items()
               if not k.startswith(("AMPUP_MEMORY_", "MEMSTORE_", "CLAUDE", "CODEX_", "CURSOR_", "COPILOT_"))
               and k not in ("OPENAI_API_KEY", "OPENROUTER_API_KEY")}
        env.update(HOME=str(self.home), TMPDIR=str(self.tmp) + "/", XDG_CONFIG_HOME=str(self.home / ".config"),
                   XDG_CACHE_HOME=str(self.home / ".cache"), GIT_CEILING_DIRECTORIES=str(self.root))
        return env

    def config_dir(self, person):
        return self.root / "people" / person

    def hook_env(self, person=None):
        """A person's hook environment: their own client config, signed in to the engine with `join` (no URL or
        token in the environment, as a plugin user has none)."""
        env = self.base_env()
        env.update(AMPUP_MEMORY_CONFIG_DIR=str(self.config_dir(person or self.person)),
                   AMPUP_MEMORY_INSTALL_DIR=str(self.bindir), AMPUP_MEMORY_CLIENT_UPDATE="off",
                   AMPUP_MEMORY_AUTOSTART="0")
        # No other client on PATH: where the launcher can't find the build in AMPUP_MEMORY_INSTALL_DIR it takes the
        # first client on PATH (a developer's own install), and the run would test that instead.
        env["PATH"] = os.pathsep.join(
            d for d in env.get("PATH", "").split(os.pathsep)
            if d and not any((Path(d) / n).exists() for n in ("ampup-memory-client", "memstore-client")))
        if self.personal:
            # The local engine, by URL: nothing to sign in to.
            env["AMPUP_MEMORY_URL"] = self.url
        return env

    def model_env(self):
        """The engine's model (the stub) and its background rounds, sped up from minutes to seconds."""
        stub = f"http://127.0.0.1:{self.model_port}/v1"
        return dict(
            AMPUP_MEMORY_MODEL_DIR=os.environ.get("AMPUP_MEMORY_MODEL_DIR",
                                                  str(Path.home() / ".cache/memstore/models")),
            AMPUP_MEMORY_EXTRACT="openai", AMPUP_MEMORY_EXTRACT_URL=stub, AMPUP_MEMORY_EXTRACT_MODEL="stand-in",
            AMPUP_MEMORY_DECIDE="off", AMPUP_MEMORY_MODEL_CACHE="off", AMPUP_MEMORY_ADVICE_HOLDOUT="0",
            AMPUP_MEMORY_ADVICE_CATALOG_CACHE=os.environ.get("AMPUP_MEMORY_ADVICE_CATALOG_CACHE", "off"),
            AMPUP_MEMORY_SESSION_SWEEP_SECS="3", AMPUP_MEMORY_SESSION_FLUSH_SECS="2",
            AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS="1", AMPUP_MEMORY_ADVICE_SECS="5",
            AMPUP_MEMORY_ADVICE_MIN_NEW="1",
            # A day of one person's sessions replayed in seconds: past the hooks' per-person start rate (20, then 6 a
            # minute), which is there for scripts running dozens of agents.
            AMPUP_MEMORY_HOOK_START_RATE="off",
            # At least the hooks' turns of a 4-CPU server (two a CPU: 8, 7 of them one person's). The engine's default
            # follows its CPUs: on the promotion gate's 2-CPU runner, every harness and mode's engine running at once,
            # it is 4 (3 a person), a person's searches go one at a time, each holding its hook's turn, and a debug
            # build's recall search takes seconds there, so a person's fourth hook request is answered busy now and
            # then. If that is a session's end, the client parks it in the outbox to go with a hook a minute or more
            # later, and none comes before the sessions are counted. On a machine with more CPUs, its own default.
            AMPUP_MEMORY_MAX_HOOKS=str(max(8, 2 * (os.cpu_count() or 1))),
        )

    def start_personal(self):
        """A stub model and one person's own engine, `serve --local` on a directory of its own."""
        env = dict(self.base_env(), **self.model_env())
        self.serve_log = self.root / "serve.log"
        self.procs.append(subprocess.Popen(
            [str(self.bindir / "ampup-memory"), "serve", "org", str(self.port), "--local", str(self.root / "local")],
            env=env, stdout=open(self.serve_log, "w"), stderr=subprocess.STDOUT))
        wait_for("the engine to be ready", lambda: self.get("/ready") is not None, 120)
        self.tokens = {"me": None}
        self.person = "me"

    def start(self):
        """A stub model, a mock sign-in provider, and the engine as a team's deployment runs it (token identity, org
        `acme`, its people signing in through the provider); then the operator's setup and each person's `join`."""
        self.model_port, self.idp_port = free_port(), free_port()
        self.stub_log = self.root / "stub.jsonl"
        self.procs.append(subprocess.Popen(
            [sys.executable, "-I", str(HERE / "stub.py"), str(self.model_port), str(self.stub_log)],
            stdout=subprocess.DEVNULL, stderr=open(self.root / "stub.err", "w")))
        if self.personal:
            return self.start_personal()
        self.persona = self.root / "persona"
        self.persona.write_text("admin")
        idp_env = dict(self.base_env(), MOCK_IDP_TTL="3600")
        # mock_idp.py needs cryptography and pyjwt: uv brings them, else this Python must have them.
        run = ["uv", "run", "-q", "--script"] if shutil.which("uv") else [sys.executable]
        self.procs.append(subprocess.Popen(
            [*run, str(SIGNIN / "mock_idp.py"), str(self.idp_port), str(self.persona)],
            env=idp_env, stdout=subprocess.DEVNULL, stderr=open(self.root / "idp.log", "w")))
        self.idp = f"http://127.0.0.1:{self.idp_port}"

        (self.root / "warehouse").mkdir()
        keys = self.root / "keys.json"
        op_env = dict(self.base_env(), AMPUP_MEMORY_CONFIG_DIR=str(self.root / "op"))
        out = subprocess.run([str(self.bindir / "ampup-memory"), "keys", "new", str(keys), "--user", "svc:operator",
                              "--admin"], env=op_env, capture_output=True, text=True, check=True)
        self.op_key = re.search(r"msk_[A-Za-z0-9_-]+", out.stdout + out.stderr).group(0)

        env = dict(self.base_env(), **self.model_env())
        env.update(
            AMPUP_MEMORY_PLATFORM="local", AMPUP_MEMORY_WAREHOUSE=f"file://{self.root / 'warehouse'}",
            AMPUP_MEMORY_INDEX_URI=str(self.root / "index"), AMPUP_MEMORY_CALLER_IDENTITY="token",
            AMPUP_MEMORY_API_KEYS=str(keys), AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS="1",
            AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS=f"{self.org}=127.0.0.1:{self.idp_port}", AMPUP_MEMORY_PUBLIC_URL=self.url,
            AMPUP_MEMORY_SECRET_KEY=base64.b64encode(os.urandom(32)).decode(), AMPUP_MEMORY_SERVE_BIND="127.0.0.1",
        )
        self.launch_engine(env)
        wait_for("the sign-in provider", lambda: http_ok(self.idp + "/.well-known/openid-configuration"), 120)

        op = [str(self.bindir / "ampup-memory")]
        op_env["HOME"] = str(self.root / "home-op")
        for args in (["auth", "login", "--server", self.url, "--api-key", self.op_key],
                     ["create-org", self.org, "--admin", "admin@example.com"],
                     ["auth", "setup", "--org", self.org, "--provider", "oidc", "--issuer", self.idp,
                      "--client-id", "memstore-cli", "--public-client"],
                     ["team", "create", "engineering", "--org", self.org],
                     ["auth", "map-group", "engineering", "--team", "engineering", "--org", self.org],
                     ["auth", "domain", "add", "example.org", "--team", "engineering", "--org", self.org]):
            r = subprocess.run(op + args, env=op_env, capture_output=True, text=True, timeout=60)
            if r.returncode != 0:
                raise RuntimeError(f"operator setup `{' '.join(args[:2])}` failed: {(r.stdout + r.stderr)[-400:]}")
        for p in PEOPLE:
            self.join(p)
        # Each person's own sign-in, to read back what is theirs (a session is its person's alone).
        self.tokens = {p: access_token(self.config_dir(p) / "credentials.json") for p in PEOPLE}
        self.person = PEOPLE_ORDER[0]

    def launch_engine(self, env):
        """The engine, as one process on this run's port and local catalog."""
        self.serve_log = self.root / "serve.log"
        self.procs.append(subprocess.Popen(
            [str(self.bindir / "ampup-memory"), "serve", "org", str(self.port)],
            env=env, stdout=open(self.serve_log, "w"), stderr=subprocess.STDOUT))
        wait_for("the engine to be ready", lambda: self.get("/ready") is not None, 120)

    def join(self, person):
        """`ampup-memory-client join <engine> --no-browser` as `person`, the provider approving at once."""
        self.persona.write_text(PEOPLE[person])
        env = dict(self.base_env(), AMPUP_MEMORY_CONFIG_DIR=str(self.config_dir(person)))
        p = subprocess.Popen([str(self.bindir / "ampup-memory-client"), "join", self.url, "--no-browser"], env=env,
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        lines = adapters.lines_of(p.stdout)
        seen, end = "", time.time() + 60
        while time.time() < end:
            line = lines.get(end)
            if line is None:
                break
            seen += line
            m = re.search(re.escape(self.idp) + r"/authorize\S*", line)
            if m:
                urllib.request.urlopen(m.group(0), timeout=30).read()
                break
        try:
            p.wait(60)
        except subprocess.TimeoutExpired:
            p.kill()
        while (line := lines.get(time.time() + 1)) is not None:
            seen += line
        if p.returncode != 0 or "Signed in as" not in seen:
            raise RuntimeError(f"join as {person} failed ({p.returncode}): {seen[-400:]}")

    def stop(self):
        for p in self.procs:
            p.send_signal(signal.SIGTERM)
        for p in self.procs:
            try:
                p.wait(10)
            except subprocess.TimeoutExpired:
                p.kill()
        if not self.keep:
            shutil.rmtree(self.root, ignore_errors=True)

    # --- the server --------------------------------------------------------------------------------------------

    def call(self, method, path, body=None, person=None):
        """A request to the engine, as `person` (signed in) or as nobody."""
        headers = {"content-type": "application/json"}
        if person and self.tokens.get(person):
            headers["authorization"] = f"Bearer {self.tokens[person]}"
        req = urllib.request.Request(self.url + path, method=method, headers=headers,
                                     data=None if body is None else json.dumps(body).encode())
        try:
            with urllib.request.urlopen(req, timeout=30) as r:
                raw = r.read()
                return json.loads(raw) if raw.strip() else {}
        except urllib.error.HTTPError as e:
            self.last_error = f"{method} {path}: {e.code} {e.read()[:300]!r}"
            return None
        except Exception as e:  # noqa: BLE001
            self.last_error = f"{method} {path}: {e}"
            return None

    def get(self, path):
        return self.call("GET", path)

    # --- hooks -------------------------------------------------------------------------------------------------

    def run_hook(self, cmd, payload, timeout, cwd=None, env_extra=None):
        """One hook as the harness runs it: a shell command, the event's JSON on stdin."""
        env = self.hook_env()
        env.update(env_extra or {})
        t = time.time()
        p = subprocess.run(cmd, shell=True, input=json.dumps(payload), text=True, capture_output=True, env=env,
                           timeout=timeout + 5, cwd=cwd or str(self.root))
        took = time.time() - t
        run = {"cmd": cmd, "event": payload.get("hook_event_name") or payload.get("hookEventName"), "code": p.returncode,
               "stdout": p.stdout, "stderr": p.stderr, "took": took, "timeout": timeout}
        self.hook_runs.append(run)
        return run

    def marks(self):
        return self.tmp / "memstore-hooks"

    def copies_running(self, since=None):
        """The copies hooks left to finish their work that are still running in this sandbox (their TMPDIR is ours),
        as (pid, seconds running, command). With `since`, only those started after it: an earlier session's end leaves
        a copy at work for a while, which is no lookup of this session's. One running for minutes is no hook's copy
        finishing a turn's work: it is listed once, so a run shows what it was, and never waited for."""
        p = subprocess.run(["pgrep", "-f", "ampup-memory-client"], capture_output=True, text=True)
        mark, found = f"TMPDIR={self.tmp}", []
        for pid in p.stdout.split():
            environ = Path(f"/proc/{pid}/environ")
            try:
                e = (environ.read_bytes().replace(b"\0", b" ").decode(errors="replace") if environ.exists() else
                     subprocess.run(["ps", "eww", "-o", "command=", "-p", pid], capture_output=True,
                                    text=True).stdout)
            except OSError:
                continue
            if mark not in e:
                continue
            ps = subprocess.run(["ps", "-o", "etime=,args=", "-p", pid], capture_output=True, text=True).stdout.strip()
            if not ps:
                continue
            etime, _, args = ps.partition(" ")
            days, _, clock = etime.rpartition("-")
            secs = int(days or 0) * 86400 + sum(int(v) * 60 ** i for i, v in enumerate(reversed(clock.split(":"))))
            if secs > 120:
                if pid not in self.long_lived:
                    self.long_lived.add(pid)
                    print(f"    (a client copy running {secs}s is not waited for: {args.strip()[:200]})", flush=True)
                continue
            if since is not None and secs > time.time() - since + 1:
                continue
            found.append((pid, secs, args.strip()))
        return found

    def settle(self, timeout=60):
        try:
            wait_for("the hooks' background copies", lambda: not self.copies_running(), timeout, 0.3)
        except TimeoutError:
            pass


def advice_blocks(ctx):
    """The advice a hook handed the agent: each block from ADVICE_LEAD to the next section the hooks write (recall,
    recent sessions), never what those other sections quote."""
    out = []
    for part in ctx.split(ADVICE_LEAD)[1:]:
        out.append(re.split(r"\n(?:From the team memory|What this user|AmpUp Memory session:)", part)[0])
    return out


def errors_in_hook_logs(sb):
    out = []
    d = sb.marks()
    if not d.is_dir():
        return out
    late = late_on_ended(sb)
    for f in sorted(d.glob("log-*")):
        for line in f.read_text(errors="replace").splitlines():
            if late and line.strip().endswith("no advice: get_advice: tool failed"):
                late -= 1
                continue
            if re.search(r"\b(error|panicked|failed)\b", line, re.I):
                out.append(f"{f.name}: {line.strip()[:300]}")
    return out


# What a request's outcome in the engine's log may be (`outcome=`): anything else is a request that went wrong.
OUTCOMES = {"ok", "none", "served"}
# The engine logs a failed background round or call as its own words then the error's (`{e:#}`), with no level:
# these are the words such lines use. Counts of nothing (`0 failed`, `0 refused`) are not failures.
# A hook's stderr that says only that the engine didn't answer in time.
HOOK_TIMED_OUT = re.compile(r"(ampup-memory-client: no AmpUp Memory server at \S+: [^\n]*timed out[^\n]*\n?)+")
ENGINE_ERROR = re.compile(r"panicked|\berror\b|\bfailed\b|\brefused\b|timed out|unavailable|not recorded|"
                          r"aren't judged|couldn't|can't|cannot", re.I)
# Counts of nothing, a round's JSON summary (its counters are named for what can go wrong) and the periodic
# resource lines are not failures.
NOTHING = re.compile(r"\b0 (failed|refused)\b|refused for their form|the sort refused|the model refused|"
                     r"refused for now|\{.*\}", re.I)
STATS = ("memory: ", "catalog in the last minute", "background rounds")


ENDED = re.compile(r"session (\S+) has ended")


def waiting_in_outbox(sb):
    """What the hooks' logs say they kept in the outbox (a write the engine was down or busy for): it goes again only
    a minute or more later, with a later hook, so a session's end kept there is missing when the sessions are counted."""
    d = sb.marks()
    kept = [line.strip()[:200] for f in sorted(d.glob("log-*")) if d.is_dir()
            for line in f.read_text(errors="replace").splitlines() if "outbox" in line]
    return f"; kept in the outbox: {kept}" if kept else ""


def late_on_ended(sb):
    """How many lookups a hook's copy made after the suite had ended their session (the engine refuses them: the
    session has ended). A person ends a session whenever they like, with a copy still at work, and the copy then
    goes without: no failure of the flow, only reported."""
    return len(ENDED.findall(sb.serve_log.read_text(errors="replace")))


def errors_in_serve_log(sb):
    out, lines = [], sb.serve_log.read_text(errors="replace").splitlines()
    ended = {m.group(1) for line in lines if (m := ENDED.search(line))}
    late = len([1 for line in lines if ENDED.search(line)])
    for line in lines:
        if ENDED.search(line) or any(f"session={s}" in line for s in ended):
            continue
        if late and "tool=get_advice outcome=tool-error" in line:
            late -= 1
            continue
        m = re.search(r"outcome=([a-z_]+)", line)
        if m and m.group(1) not in OUTCOMES:
            out.append(line.strip()[:300])
        elif not line.startswith(STATS) and ENGINE_ERROR.search(NOTHING.sub("", line)):
            out.append(line.strip()[:300])
    return out


def run_harness(name, bindir, keep, settle_secs, personal=False):
    if name == PODS:
        import pods
        return pods.run(bindir, keep)
    ad = adapters.ADAPTERS[name]
    fails = Failures()
    sb = Sandbox(name, bindir, keep, personal)
    name = f"{name} (personal)" if personal else name
    print(f"== {name}  ({sb.root})", flush=True)
    try:
        sb.start()
        print("  install", flush=True)
        hooks = ad.install(sb)
        fails.check(hooks, f"{name}: the install wired no hooks")
        if not hooks:
            return fails

        print(f"  ingest {len(TRACES)} sessions", flush=True)
        # Each kind of task's sessions alternate between the people, so each kind has runs of both.
        seen = {}
        for t in TRACES:
            n = seen[t["topic"]] = seen.get(t["topic"], -1) + 1
            people = list(sb.tokens)
            sb.person = people[n % len(people)]
            ad.replay(sb, hooks, t)
        # A last session's requests are graded by the person's next message, which opens their next session: each
        # person signs off with one, as people do, so their last task is graded now and not only once the queries
        # below start (on a slow machine, after the wait for advice had given up).
        closing = []
        for i, person in enumerate(sb.tokens):
            sb.person = person
            t = dict(CLOSING, id=f"t{90 + i}", steps=[["user", f"{CLOSING['steps'][0][1]} ({i + 1})"],
                                                     *CLOSING["steps"][1:]])
            closing.append(t)
            ad.replay(sb, hooks, t)
        sb.person = next(iter(sb.tokens))
        sb.settle(settle_secs)

        want = sorted(next(s[1] for s in t["steps"] if s[0] == "user") for t in TRACES + closing)
        sb.last_error = ""  # not the engine's start, polled before it listened
        try:
            got = wait_for("the sessions on the engine", lambda: (lambda g: g if g == want else None)(
                ad.sessions_held(sb, want)), 120, 2)
        except TimeoutError:
            got = ad.sessions_held(sb, want)
        fails.check(got == want, f"{name}: the engine lists {len(got)} of {len(want)} sessions under "
                                 f"sessions/{name}: missing {sorted(set(want) - set(got))}, extra "
                                 f"{sorted(set(got) - set(want))} ({getattr(sb, 'last_error', '')})"
                                 f"{waiting_in_outbox(sb) if got != want else ''}")

        print("  wait for advice to be learned", flush=True)
        try:
            wait_for("advice learned", lambda: adapters.advice_learned(sb) >= 3, 240, 3)
        except TimeoutError as e:
            fails.check(False, f"{name}: {e} (serve.log tail: {sb.serve_log.read_text()[-600:]!r})")

        # A note is listed a few seconds before it is served (the engine rebuilds what each caller may read in the
        # background): ask a topic's question until its advice reaches the session, then the checked queries.
        print("  wait for advice to be served", flush=True)
        probe = dict(next(q for q in QUERIES if q.get("topic") == "billing-tests"), id="probe",
                     prompt="Get the billing test suite green again")
        try:
            wait_for("advice served", lambda: ADVICE_LEAD in (ad.query(sb, hooks, probe) or ""), 120, 2)
        except TimeoutError as e:
            fails.check(False, f"{name}: {e}: notes are listed but none reached a session")

        print(f"  {len(QUERIES)} queries", flush=True)
        for q in QUERIES:
            sb.person = next(iter(sb.tokens))
            ctx = ad.query(sb, hooks, q) or ""
            (sb.root / f"query-{q['id']}.txt").write_text(ctx)
            blocks = advice_blocks(ctx)
            has = bool(blocks)
            said = [k for k, phrase in TOPICS.items() if any(phrase in b for b in blocks)]
            at = getattr(ad, "delivered", None)
            ad.delivered = None
            print(f"    {q['id']} {'advice ' + ','.join(said) if has else 'none'}{f' (at its {at})' if has and at else ''}"
                  f"  {q['prompt'][:60]}", flush=True)
            if q["topic"]:
                fails.check(has and said == [q["topic"]],
                            f"{name}: query {q['id']} ({q['prompt']!r}) should get the {q['topic']} advice "
                            f"({TOPICS[q['topic']]!r}) and no other; got {said or 'none'}: {ctx[-600:]!r}")
            else:
                fails.check(not has, f"{name}: query {q['id']} ({q['prompt']!r}) is of no kind of task the sessions "
                                     f"showed, yet got advice: {ctx[-600:]!r}")

        # No errors anywhere on the way.
        for r in sb.hook_runs:
            fails.check(r["code"] == 0, f"{name}: hook `{r['cmd']}` exited {r['code']}: {r['stderr'][-300:]}")
            fails.check(r["took"] <= r["timeout"], f"{name}: hook `{r['cmd']}` took {r['took']:.1f}s > {r['timeout']}s")
            if HOOK_TIMED_OUT.fullmatch(r["stderr"].strip()):
                # A hook that gave the engine its few seconds and went on without it, as hooks must: on a slow
                # runner's debug build that happens under load. What reached the agent is checked below.
                print(f"    warning: hook `{r['cmd']}` timed out on the engine: {r['stderr'].strip()[-200:]}",
                      flush=True)
            else:
                fails.check(not r["stderr"].strip(),
                            f"{name}: hook `{r['cmd']}` wrote to stderr: {r['stderr'][-300:]}")
            err = ad.output_error(r["stdout"])
            fails.check(not err, f"{name}: hook `{r['cmd']}` printed {err}: {r['stdout'][:200]!r}")
        # The hooks ran the build under test: the plugin's launcher installed no client of its own (a released one,
        # downloaded to ~/.local/bin) into the sandbox, which it does when it can't find the one it was pointed at.
        installed = sb.home / ".local" / "bin"
        for f in installed.glob("ampup-memory-client*") if installed.is_dir() else []:
            fails.check(False, f"{name}: a client was installed at {f}: the hooks didn't all run the build under test")
        for e in errors_in_hook_logs(sb):
            fails.check(False, f"{name}: hook log: {e}")
        for e in errors_in_serve_log(sb):
            fails.check(False, f"{name}: serve.log: {e}")
        if late := late_on_ended(sb):
            print(f"    note: {late} lookup(s) a hook's copy made after its session ended went without", flush=True)
    except Exception as e:  # noqa: BLE001
        fails.check(False, f"{name}: {type(e).__name__}: {e}")
    finally:
        sb.stop()
    print(f"  {'ok' if not fails else f'{len(fails)} failure(s)'}", flush=True)
    return fails


def run_parallel(runs, a):
    """Each run in a process of its own (its sandbox, engine and stub are its own already), `a.jobs` at once; each
    one's output printed whole as it finishes. The failures of each, as its last lines say them."""
    import concurrent.futures as cf

    def one(run):
        h, personal = run
        cmd = [sys.executable, str(Path(__file__).resolve()), h, "--mode", "personal" if personal else "team",
               "--bin", str(a.bin), "--settle", str(a.settle), "--jobs", "1"] + (["--keep"] if a.keep else [])
        started = time.time()
        p = subprocess.run(cmd, capture_output=True, text=True)
        return run, p, time.time() - started

    allf = []

    def report(fut):
        nonlocal allf
        (h, personal), p, took = fut.result()
        out = p.stdout + p.stderr
        print(out.split("\n\nFAILED:")[0].split("\n\nok:")[0].rstrip(), f"\n  ({took:.0f} s)", flush=True)
        if p.returncode:
            name = f"{h} (personal)" if personal else h
            lines = [l[3:] for l in out.splitlines() if l.startswith(" - ")]
            allf += lines or [f"{name}: exited {p.returncode}: {out[-600:]!r}"]

    # With no embedding model on this machine yet (a fresh runner), the first run fetches it alone: every engine
    # fetching it at once into the one directory fails them all.
    models = Path(os.environ.get("AMPUP_MEMORY_MODEL_DIR", str(Path.home() / ".cache/memstore/models")))
    fetched = models.is_dir() and any(m.name.startswith("models--") for m in models.iterdir())
    with cf.ThreadPoolExecutor(max_workers=a.jobs or len(runs)) as pool:
        if not fetched and len(runs) > 1:
            print(f"no embedding model in {models} yet: the first run fetches it before the rest start", flush=True)
            report(pool.submit(one, runs[0]))
            runs = runs[1:]
        for fut in cf.as_completed([pool.submit(one, r) for r in runs]):
            report(fut)
    return allf


# Codex on two engines sharing a catalog (pods.py): a deployment's flows across its pods, team mode only.
PODS = "codex-pods"
KNOWN = [*adapters.ADAPTERS, PODS]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("harness", nargs="*", default=KNOWN)
    ap.add_argument("--bin", default=str(REPO / "target/debug"), help="where ampup-memory and ampup-memory-client are")
    ap.add_argument("--keep", action="store_true", help="keep each sandbox (store, logs) for a look")
    ap.add_argument("--settle", type=float, default=60, help="seconds to let hook copies finish after ingest")
    ap.add_argument("--mode", choices=["team", "personal", "both"], default="both",
                    help="team: a team's deployment, two people signed in (team advice); personal: one person's own "
                         "`serve --local` (their own advice); both (the default)")
    ap.add_argument("--jobs", type=int, default=0,
                    help="runs at once, each harness and mode in its own process (default: all of them; 1: one by one)")
    a = ap.parse_args()
    unknown = [h for h in a.harness if h not in KNOWN]
    if unknown:
        sys.exit(f"unknown harness {unknown}; known: {KNOWN}")
    # The hooks run the client in --bin, which a hook's self-update could replace with a released one: the run must
    # have tested the build it was given.
    client = Path(a.bin) / "ampup-memory-client"
    before = hashlib.sha256(client.read_bytes()).hexdigest()
    runs = [(h, personal) for h in a.harness
            for personal in {"team": [False], "personal": [True], "both": [False, True]}[a.mode]
            if not (h == PODS and personal)]
    allf = []
    if a.jobs == 1 or len(runs) == 1:
        for h, personal in runs:
            allf += run_harness(h, a.bin, a.keep, a.settle, personal)
    else:
        allf = run_parallel(runs, a)
    if hashlib.sha256(client.read_bytes()).hexdigest() != before:
        allf.append(f"{client} changed during the run: a hook replaced the client under test")
    print()
    if allf:
        print(f"FAILED: {len(allf)}")
        for f in allf:
            print(" -", f)
        sys.exit(1)
    print(f"ok: {', '.join(a.harness)}")


if __name__ == "__main__":
    main()
