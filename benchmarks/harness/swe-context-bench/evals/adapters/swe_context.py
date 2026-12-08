"""Codex inside isolated upstream SWE-ContextBench containers; official execution grading.

The agent is the Codex CLI (Linux 0.161.0, mounted read-only) with OpenRouter as its model provider: a `harness: codex`
model in evals/models.yaml (GPT-6 Luna at medium effort is the protocol's; Sol and Haiku 5.5 run the same harness).
Each container gets an empty CODEX_HOME of its own and OPENROUTER_API_KEY as its one key (evals/codex.py); no ChatGPT
sign-in reaches it. Recorded sessions solved on a sign-in keep their saved attempts, which a resume grades again.
"""
import atexit
import hashlib
import json
import os
import platform
import re
import shlex
import socket
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request
import uuid

from evals import codex, keys, or_proxy, results as R, specs
from evals.adapters import Adapter, InfraError
from evals.session import git_pin

BASE = Path(R.ROOT)/'swe-context-bench'
VENDOR = BASE/'vendor/SWEContextBench'
# GPT-6 Luna's API list price: what a recorded attempt solved on the ChatGPT sign-in is priced at (API-equivalent, as
# report_full.py prices the published runs). A new attempt is priced at its model's OpenRouter list price (codex.cost).
PRICING = BASE/'data/gpt-6-luna-pricing-2026-10-17.json'
VERSION = '0.161.0'


def usage_cost(usage):
    """API-equivalent USD for one sign-in Codex turn's usage; None when no usage was recorded (never a zero bill)."""
    if not usage or usage.get('input_tokens') is None:
        return None
    rate = {k: float(v)/1e6 for k, v in json.loads(PRICING.read_text())['usd_per_million_tokens'].items()}
    inp, cache = usage['input_tokens'], usage.get('cached_input_tokens') or 0
    writes, out = usage.get('cache_write_input_tokens') or 0, usage.get('output_tokens') or 0
    return round((inp-cache-writes)*rate['uncached_input_tokens'] + cache*rate['cached_input_tokens']
                 + writes*rate['cache_write_input_tokens'] + out*rate['output_tokens'], 6)


SHIM_KEY = 'no-key-claude-shim'   # OPENROUTER_API_KEY in a shim agent's container: Codex sends it, nothing reads it


def memory_token(arm=None):
    configured = (arm or {}).get('serve', {}).get('token_file')
    path = Path(configured) if configured else Path(os.environ.get('SCB_MEMORY_TOKEN_FILE', str(BASE/'.cache/gateway-token')))
    if not path.is_absolute():
        path = Path(R.ROOT)/path
    return path.read_text().strip()


PROMPT = """Fix the issue below in /testbed. Inspect the existing source, implement the fix, and run
relevant local tests. Leave your changes in the working tree, including useful regression tests.
Do not commit. Do not fetch git history, search the web, or look up this issue or its solution online.
Use only the issue, current source and installed dependencies{memory_scope}. Historical advice can be
outdated: verify it against this checkout. Finish with a concise explanation and tests run.

Repository: {repo}
Issue:
{problem_statement}
{memory_note}
"""
MEMORY_NOTE = """
You have read-only memstore MCP tools containing goal-oriented AIP procedures compiled from
past tasks. Read the active memory purpose with the goals tool, identify your task's goal,
and search query_memory with
{"query":{"find":"passages","text":"<repository and goal/symptom>","evidence":{"source":["aip"]},"limit":5,"recency":false,"diverse":false}}.
Read relevant procedures with query_memory using {"query":{"find":"passages","id":["<hit id>"]}}.
Search hit ids include a chunk suffix such as #1; use these with query_memory, not get_episode.
Use get_episode only when you have a full episode id. Read adjacent chunks if a procedure is truncated.
Follow applicable AIP steps and their input/output dependencies, checking trigger and exclusion
conditions. You can revise the goal and search again when evidence changes. A procedure is guidance,
not proof of this bug's cause. Do not write current-task findings back to the frozen memory.
"""

MEMORY_NOTE_V2 = """
You have read-only memstore tools for historical coding experience. Read goals to understand the
memory purpose, then call recall_memory with {"query":"<specific symptom, symbols, and intended goal>","limit":5}.
Search is already restricted to this repository. Read promising records with {"id":"<returned id>"};
this returns the COMPLETE record. Procedures link to original cases via evidence_ids, readable the same way.
Check triggers, exclusions, version differences, and current code before applying a lesson. If the
mechanism differs, discard it. Search again when your diagnosis changes. Use memory only where it
adds concrete evidence; proceed independently when no case applies. Do not write evaluation findings back.
"""


MEMORY_NOTE_V4 = """
You have read-only memstore tools for historical coding memory. Read goals, then call recall_memory
with {"query":"<specific symptom, symbols, and intended goal>","limit":5}. Search is restricted to
this repository. Read promising records with {"id":"<returned id>"} for the COMPLETE record.
Only this arm's assigned representations are available; related_records links other available views.
Raw cases contain historical problems and agent summaries. Facts report observations with source quotes.
AIP procedures suggest steps with applicability conditions. Historical claims are unverified; none proves
the current bug's cause. Reproduce the current issue and check its code path,
then compare mechanisms, invariants, and version constraints before adopting a historical repair.
Discard inapplicable advice. Do not write current-task findings back to frozen memory.
"""


# The memory arms served by evals/adapters/drivers/swe_memory_gateway.py (`memory_protocol: cases-v1`): AmpUp without a
# goal (memstore), generic memory (OpenViking) and AmpUp with a goal (memstore plus get_advice) read the same cases
# through the same two tools, so only the memory system, and the advice, differ.
MEMORY_NOTE_CASES = """
You have read-only memory tools over past coding tasks in this repository. Each record is a historical
issue with the final summary another agent wrote after attempting it; that summary is unverified and may
be wrong. Call search_memory with {"query":"<symptom, symbols, error text>"} to find related cases, and
read_memory with {"id":"<case id>"} to read one in full. A past case is evidence, not proof: reproduce the
current issue and check its code path before adopting a historical repair. Search again when your
diagnosis changes.
"""

ADVICE_NOTE = """
Call get_advice once, before you start: it prints this organization's advice for this kind of task, a
note learned from scored past attempts, with the procedures it links. Follow it unless the code
contradicts it. It may say it has none: then carry on as usual.
"""


def memory_note(arm):
    if not arm.get('memory'):
        return ''
    if arm.get('memory_protocol') == 'cases-v1':
        return MEMORY_NOTE_CASES + (ADVICE_NOTE if arm.get('advice') else '')
    if arm.get('memory_protocol') == 'shared-native-v5':
        return MEMORY_NOTE_V4.replace('; related_records links other available views.', '.')
    if arm.get('memory_protocol') == 'representations-v4':
        return MEMORY_NOTE_V4
    return MEMORY_NOTE_V2 if arm.get('recall_mode') else MEMORY_NOTE


def cmd(args, **kw):
    return subprocess.run([str(a) for a in args], capture_output=True, text=True, **kw)


def pull_image(image, auth_wait_s=0):
    """Wait for credential recovery before starting a solver, without changing its attempt."""
    deadline = time.monotonic() + auth_wait_s
    while True:
        pull = cmd(['docker', 'pull', '--platform', 'linux/amd64', image], timeout=1200)
        if not pull.returncode:
            return
        auth_error = any(s in pull.stderr.lower() for s in
                         ('authentication failed', 'unauthorized', 'unauthenticated'))
        remaining = deadline - time.monotonic()
        if not auth_error or remaining <= 0:
            raise InfraError(f'Image pull failed: {pull.stderr[-300:]}')
        print(f'Waiting for registry credential recovery: {image}', flush=True)
        time.sleep(min(60, remaining))


def toolchain_path(image_info):
    native_env = dict(v.split('=', 1) for v in image_info.get('Config', {}).get('Env', []) if '=' in v)
    return '/opt/codex/codex-path:/opt/conda/envs/testbed/bin:/opt/miniconda3/envs/testbed/bin:'+native_env.get('PATH', '/usr/local/bin:/usr/bin:/bin')


def configure_toolchain_path(container, path):
    # Non-interactive login shells can reset the image's PATH in /etc/profile.
    profile = ('if [ ! -f /root/.bash_profile ]; then '
               'if [ -f /root/.bash_login ]; then printf "%s\\n" ". /root/.bash_login"; '
               'elif [ -f /root/.profile ]; then printf "%s\\n" ". /root/.profile"; fi '
               '> /root/.bash_profile; fi; cat >> /root/.bash_profile')
    configured = cmd(['docker', 'exec', '-i', container, 'sh', '-c', profile],
                     input='\nexport PATH='+shlex.quote(path)+':"$PATH"\n')
    if configured.returncode:
        raise InfraError('Cannot preserve the task image toolchain PATH')


def strip_reasoning(value):
    if isinstance(value, dict):
        return {k: strip_reasoning(v) for k, v in value.items()
                if k not in {'encrypted_content', 'codex_reasoning', 'reasoning_details'}}
    if isinstance(value, list):
        return [strip_reasoning(v) for v in value]
    return value


def terminal_solver_error(events, returncode):
    """A failed service turn is infrastructure; an enforced agent deadline is a score."""
    if returncode in (0, 124):
        return None
    for event in reversed(events):
        if event.get('type') == 'turn.completed':
            return None
        if event.get('type') == 'turn.failed':
            return str((event.get('error') or {}).get('message', 'Codex turn failed'))[:500]
    return None


def openrouter_key(bench):
    """OPENROUTER_API_KEY: the environment's, else the benchmark pool's secret file (evals/vms.yaml), which a VM gets
    over ssh. Read as a value, never sourced, so nothing else in the file is set (evals/keys.py)."""
    if os.environ.get(keys.ONLY):
        return os.environ[keys.ONLY]
    from evals import remote
    pool = remote.config()['pools'].get((bench.get('remote') or {}).get('pool')) or {}
    for s in pool.get('secrets') or []:
        p = Path(R.ROOT)/s
        if p.is_file():
            got = keys.value(p.read_bytes())
            if got:
                return got
    return None


def bridge_gateway():
    """The address task containers reach this host at (`host.docker.internal`): the bridge's gateway on Linux, the
    loopback on Docker Desktop, which forwards host.docker.internal to it."""
    if platform.system() != 'Linux':
        return '127.0.0.1'
    got = cmd(['docker', 'network', 'inspect', 'bridge', '-f', '{{(index .IPAM.Config 0).Gateway}}']).stdout.strip()
    return got or '172.17.0.1'


def start_proxy(port, log, cache_on, tries=8, upstream=None):
    """evals/or_proxy.py in a thread of this run, on the first free port from `port`; returns the port. `upstream`
    (host, port): it forwards there instead of OpenRouter (the claude -p shim's tunnel, for a shim agent)."""
    from http.server import ThreadingHTTPServer
    host = bridge_gateway()
    class Server(ThreadingHTTPServer):
        request_queue_size = 64   # every worker's agent at once, and then some (the default is 5)
    for p in range(port, port+tries):
        try:
            srv = Server((host, p), or_proxy.make_handler(str(log), cache_on, upstream=upstream))
        except OSError:
            continue
        srv.daemon_threads = True
        threading.Thread(target=srv.serve_forever, daemon=True, name='or-proxy').start()
        return p
    raise SystemExit(f'no free port for the OpenRouter pass-through in {port}-{port+tries-1} on {host}')


def gateway_up(arm):
    """Whether the arm's memory answers its preflight URL with the arm's token."""
    try:
        request = urllib.request.Request(arm['serve']['preflight_url'], headers={'Authorization': 'Bearer '+memory_token(arm)})
        urllib.request.urlopen(request, timeout=5).close()
        return True
    except (OSError, ValueError):   # no token file yet, refused, not listening
        return False


def start_gateway(bench, arms, log_dir, timeout_s=600):
    """One memory gateway (`serve.gateway`, evals/adapters/drivers/swe_memory_gateway.py) for every memory arm of the
    session that names it, unless every one already answers: on a VM each shard starts its own, again after a
    preemption. It listens on 0.0.0.0 (containers reach it at host.docker.internal; the preflight at 127.0.0.1), logs
    into the session's traces, gets this process's environment (OPENROUTER_API_KEY alone, for OpenViking's query
    embeddings) and stops when this process does. Returns its Popen, or None when nothing was started."""
    served = [a for a in arms if a.get('memory') and (a.get('serve') or {}).get('gateway')]
    if not served or all(gateway_up(a) for a in served):
        return None
    gateways = {a['serve']['gateway'] for a in served}
    ports = {urllib.parse.urlparse(a['serve']['preflight_url']).port for a in served}
    if len(gateways) != 1 or len(ports) != 1:
        raise SystemExit(f'one memory gateway serves every arm of a session: {sorted(gateways)} on ports {sorted(ports)}')
    log_dir = Path(log_dir)
    log_dir.mkdir(parents=True, exist_ok=True)
    out = open(log_dir/'gateway.out', 'a')
    proc = subprocess.Popen([sys.executable, str(Path(R.ROOT)/gateways.pop()), '--bench', bench['name'],
                             '--arms', ','.join(a['name'] for a in served), '--host', '0.0.0.0',
                             '--port', str(ports.pop()), '--log', str(log_dir)],
                            cwd=R.ROOT, stdout=out, stderr=subprocess.STDOUT, start_new_session=True)

    def stop():
        if proc.poll() is None:
            proc.terminate()   # the gateway stops the memory servers it started
            try:
                proc.wait(timeout=60)
            except subprocess.TimeoutExpired:
                proc.kill()
        out.close()
    atexit.register(stop)
    t0 = time.time()
    while not all(gateway_up(a) for a in served):
        if proc.poll() is not None or time.time()-t0 > timeout_s:
            stop()
            tail = (log_dir/'gateway.out').read_text(errors='replace')[-1500:]
            raise SystemExit(f'the memory gateway did not come up for {", ".join(a["name"] for a in served)}:\n{tail}')
        time.sleep(2)
    return proc


# The upstream grader's report when the model's patch applied but then none of the requested tests ran
# (swebench_memory/harness/run_evaluation.py, step 4): the same image and test command collected them minutes before,
# without the patch. It is the patch's outcome (an import or syntax error it introduced stops the test runner), so it
# is a miss, as "Patch failed" is, not infrastructure (the user's call, 2026-10-21).
ZERO_AFTER_PATCH = re.compile(r'Verifier setup failed: collected 0 tests after patch for (\S+); '
                              r'expected (\d+) requested tests')
BEFORE_PATCH = re.compile(r'^Tests BEFORE model patch\n=+\nCollected (\d+) test\(s\)$', re.M)
AFTER_PATCH = re.compile(r'^Tests AFTER model patch\n=+\nCollected 0 test\(s\)$', re.M)
UNRUNNABLE_REASON = ('the model patch applied and left none of the requested tests runnable '
                     '(the grader collected 0 after the patch, and tests_before_patch before it)')


def patch_left_no_tests(task, report, directory):
    """How many requested tests the grader ran before the model patch, when its report is "collected 0 tests after
    patch" for this task and its own output shows that run; else None. Every other grader error stays infrastructure:
    an image it can't find or pull, 0 tests before the patch (the environment), a test-patch or image-commit failure,
    a crash (no report), and timeouts, which upstream reports per test as TIMEOUT, never as 0 collected."""
    m = ZERO_AFTER_PATCH.fullmatch(report.get('error') or '')
    if (not m or m.group(1) != task or report.get('resolved') or report.get('patch_applied') is not True
            or report.get('failure_type') != 'verifier_setup_failed'):
        return None
    out = Path(directory)/'verifier'/'test_output.txt'
    text = out.read_text(errors='replace') if out.is_file() else ''
    before = BEFORE_PATCH.search(text)
    if not before or not int(before.group(1)) or not AFTER_PATCH.search(text):
        return None
    return int(before.group(1))


# One task image is repaired at a time on a machine (`SWEContext.base_image`): its arms start at once, and none may pull
# the published image again while another is resetting it.
BASE_REPAIR_LOCK = threading.Lock()
REPAIR_LABEL = 'evals.base-repair'


class SWEContext(Adapter):
    def __init__(self, bench, session_dir):
        super().__init__(bench, session_dir)
        self.data_dir = Path(R.ROOT)/bench.get('harness', {}).get('data_dir', 'swe-context-bench/data')
        self.case_dir = VENDOR/'cases'/bench.get('harness', {}).get('case_directory', 'SWEContextBench Lite')
        self.tasks = {r['instance_id']: r for r in map(json.loads, (self.data_dir/'tasks.jsonl').read_text().splitlines())}
        self.binary_dir = BASE/'.cache/codex/package/vendor/x86_64-unknown-linux-musl'

    def preflight(self, arms, model, customer):
        if any(a.get("pending_build") for a in arms):
            raise SystemExit("GM2/AIP ablation build is not frozen; compile and pin it before running")
        self.release_arms = [a['name'] for a in arms]
        if not codex.is_agent(model):
            raise SystemExit(f"The solver is Codex through OpenRouter: name a `harness: codex` model "
                             f"(gpt6-luna-codex is the protocol's), not {model.get('name') or model['llm']}")
        if codex.shim(model):
            # Claude Code's subscription through the laptop's evals/claude_shim.py: this VM's tunnel to it must answer,
            # and the agent's calls go there through the pass-through below
            if not self.bench['harness'].get('openrouter_proxy'):
                raise SystemExit(f"{model['name']}: Codex reaches the shim through evals/or_proxy.py; the benchmark "
                                 "needs `harness.openrouter_proxy`")
            from evals.adapters.orca import shim_reachable
            shim_reachable(model)
        key = openrouter_key(self.bench)
        if not key:
            raise SystemExit('The solver calls OpenRouter: export OPENROUTER_API_KEY, or put it in the pool\'s secret '
                             'file (evals/vms.yaml; evals/MINI.md, The one key)')
        os.environ[keys.ONLY] = key   # passed to `docker exec` by name (solver_cli), never in an argument
        if cmd(['docker', 'info']).returncode:
            raise SystemExit('Docker must be running')
        binary = self.binary_dir/'bin/codex'
        if not binary.exists():
            raise SystemExit('Install the Linux Codex distribution; see swe-context-bench/README.md')
        memory = {}
        # its logs per machine, as or_proxy's: a session's shards come back into one folder
        self.gateway = start_gateway(self.bench, arms, Path(self.session_dir)/'traces'/'_gateway'/socket.gethostname())
        for arm in arms:
            if arm.get('memory'):
                request = urllib.request.Request(arm['serve']['preflight_url'], headers={'Authorization': 'Bearer '+memory_token(arm)})
                with urllib.request.urlopen(request, timeout=10) as response:
                    state = json.load(response)
                expected = specs.build(arm)['id']
                if 'build' in state:   # swe_memory_gateway.py names the arm's build as evals.specs.build does
                    if state['build'] != expected or not state.get('read_only'):
                        raise SystemExit(f'Memory gateway serves {state["build"]} for {arm["name"]}, not the '
                                         f'pinned {expected}')
                elif ('sha256:'+state['sha256'] != expected or not state.get('read_only')
                    or (arm.get('recall_mode') and state.get('mode') != arm['recall_mode'])):
                    raise SystemExit('Memory gateway does not match the pinned read-only build')
                memory[arm['name']] = state
        proxy = self.bench['harness'].get('openrouter_proxy')
        self.proxy = None
        if proxy:
            # Every agent call goes through evals/or_proxy.py on this machine: it adds Anthropic's cache_control,
            # which Codex can't, and logs what OpenRouter charged for each call (a row's cost_usd)
            log = Path(self.session_dir)/'traces'/'_openrouter'/f'calls-{socket.gethostname()}.jsonl'
            log.parent.mkdir(parents=True, exist_ok=True)
            up = urllib.parse.urlparse(model['api_base']) if codex.shim(model) else None
            port = start_proxy(int(proxy.get('port', 9411)), log, bool(proxy.get('cache', True)),
                               upstream=(up.hostname, up.port) if up else None)
            self.proxy = {'port': port, 'log': log, 'cache': bool(proxy.get('cache', True)),
                          'base_url': f'http://host.docker.internal:{port}/api/v1',
                          **({'upstream': model['api_base']} if up else {})}
        return {'upstream': git_pin(str(VENDOR)), 'codex_version': VERSION,
                'codex_sha256': hashlib.sha256(binary.read_bytes()).hexdigest(),
                'adapter_sha256': hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
                'platform': 'linux/amd64', 'reasoning_effort': codex.effort(model),
                'agent': {'model': codex.slug(model), 'key': 'OPENROUTER_API_KEY',
                          'config': codex.agent_config(model, *((self.proxy['base_url'], {or_proxy.RUN_HEADER: '<run id>'})
                                                                if self.proxy else ()))},
                'openrouter_proxy': ({'module': 'evals/or_proxy.py', 'cache_control': or_proxy.CACHE if self.proxy['cache'] else None,
                                      'sha256': hashlib.sha256(Path(or_proxy.__file__).read_bytes()).hexdigest(),
                                      **({'upstream': self.proxy['upstream'] + ' (the laptop\'s claude -p shim, '
                                          'through this machine\'s tunnel)'} if self.proxy.get('upstream') else {})}
                                     if self.proxy else None),
                'timeout_s': self.bench['harness']['timeout_s'], 'memory': memory,
                **({'repair_base': self.repairs()} if self.repairs() else {}),
                'docker_network': self.bench['harness'].get('docker_network', 'bridge'),
                'dataset': json.loads((self.data_dir/'manifest.json').read_text())}

    def repairs(self):
        """`harness.repair_base`: {task: {image_head, then?}}, the tasks whose published image's /testbed is another
        commit (`image_head`) than the task's base_commit (evals/adapters/README.md, "Base-commit repair")."""
        return self.bench.get('harness', {}).get('repair_base') or {}

    def base_image(self, task, image):
        """For a task listed in `repair_base` only: make the local image under the task's own tag the published image
        with /testbed reset to the task's base commit, before any of its agents starts and before its grader runs, so
        the agent and the unchanged official grader (which uses the image under that tag) both see the base commit.
        Returns what was done; a listed image at neither commit is an infrastructure failure. Every other task returns
        None at once, without a Docker command, so its setup is exactly as before."""
        fix = self.repairs().get(task)
        if not fix:
            return None
        data = self.tasks[task]
        base, published = data['base_commit'], fix['image_head']
        with BASE_REPAIR_LOCK:
            if cmd(['docker', 'image', 'inspect', image]).returncode:
                pull_image(image, self.bench['harness'].get('image_auth_wait_s', 0))
            head = self.image_head(image)
            if head == published:
                self.reset_image(image, data, fix)
                head = self.image_head(image)
            if head != base:
                raise InfraError(f'Image base mismatch: expected {data["base_commit"]}, got {head}; repair_base '
                                 f'resets only {published}')
            info = json.loads(cmd(['docker', 'image', 'inspect', image]).stdout)[0]
        labels = (info.get('Config') or {}).get('Labels') or {}
        return {'image_id': info['Id'], 'head': base, 'published_head': published,
                'published_image_id': labels.get(f'{REPAIR_LABEL}.published-image'),
                'published_digest': labels.get(f'{REPAIR_LABEL}.published-digest'),
                'repair': labels.get(f'{REPAIR_LABEL}.repair')}

    def image_head(self, image):
        got = cmd(['docker', 'run', '--rm', '--platform', 'linux/amd64', '--network', 'none', image,
                   'git', '-C', '/testbed', 'rev-parse', 'HEAD'], timeout=300)
        if got.returncode:
            raise InfraError(f'Cannot read the image\'s /testbed commit: {got.stderr[-300:]}')
        return got.stdout.strip()

    def reset_image(self, image, data, fix):
        """The published image with /testbed at the base commit (fetched from the task's repository if the image's
        history lacks it), `git clean -fd`, then the fix's `then` commands in /testbed, if any; committed under the
        same tag, its command and labels kept, with labels naming what it was made from."""
        base = data['base_commit']
        info = json.loads(cmd(['docker', 'image', 'inspect', image]).stdout)[0]
        name = 'scb-base-'+uuid.uuid4().hex[:12]
        if cmd(['docker', 'run', '-d', '--name', name, '--platform', 'linux/amd64', image, 'sleep', 'infinity']).returncode:
            raise InfraError('Cannot start the image to repair it')
        def git(*args, timeout=300):
            return cmd(['docker', 'exec', name, 'git', '-C', '/testbed', *args], timeout=timeout)
        try:
            if git('cat-file', '-e', base+'^{commit}').returncode:
                fetched = git('fetch', '--depth', '1', 'https://github.com/'+data['repo']+'.git', base, timeout=900)
                if fetched.returncode:
                    raise InfraError(f'Cannot fetch the base commit: {fetched.stderr[-300:]}')
            steps = [git('reset', '--hard', base), git('clean', '-fd')]
            steps += [cmd(['docker', 'exec', '-w', '/testbed', name, 'bash', '-lc', c], timeout=900)
                      for c in fix.get('then') or []]
            failed = next((s for s in steps if s.returncode), None)
            if failed:
                raise InfraError(f'Cannot reset the image to its base commit: {failed.stderr[-300:]}')
            if git('rev-parse', 'HEAD').stdout.strip() != base or git('status', '--porcelain').stdout.strip():
                raise InfraError('The repaired /testbed is not a clean checkout of the base commit')
            repair = 'git reset --hard <base>; git clean -fd' + ''.join(f'; {c}' for c in fix.get('then') or [])
            config = info.get('Config') or {}
            labels = {'published-image': info['Id'], 'published-digest': (info.get('RepoDigests') or [''])[0],
                      'published-head': fix['image_head'], 'repair': repair}
            changes = [f'LABEL {REPAIR_LABEL}.{k}={json.dumps(v)}' for k, v in labels.items()]
            changes.append('CMD '+json.dumps(config.get('Cmd') or []))
            committed = cmd(['docker', 'commit', *[a for c in changes for a in ('--change', c)], name, image],
                            timeout=900)
            if committed.returncode:
                raise InfraError(f'Cannot commit the repaired image: {committed.stderr[-300:]}')
        finally:
            cmd(['docker', 'rm', '-f', name])

    def describe(self, task, arm, model, customer, run):
        via = "Claude Code's subscription (claude -p shim)" if codex.shim(model) else 'OpenRouter'
        return (f'{task} · {arm["name"]}: Codex {VERSION} / {codex.slug(model)} {codex.effort(model)} through {via} '
                'in upstream Docker; official test grader')

    def image(self, task):
        template = self.bench['harness'].get('image_template', 'jiayuanz3/swecontextbench:{tag}')
        return template.format(task=task, tag=task.replace('__', '.').lower(),
                               official_id=task.replace('__', '_1776_').lower())

    def container_args(self, name, image, solver_path):
        """`docker run` for a solver container: the Linux Codex read-only at /opt/codex, and an empty tmpfs of the
        container's own as its CODEX_HOME (no auth.json, no config.toml). No key goes in here."""
        return ['docker', 'run', '-d', '--name', name, '--platform', 'linux/amd64', '--cpus', '2',
                '--memory', '6g', '-v', f'{self.binary_dir}:/opt/codex:ro',
                '--add-host', 'host.docker.internal:host-gateway',
                '--tmpfs', '/codex-home', '-e', 'CODEX_HOME=/codex-home',
                '-e', 'PATH='+solver_path,
                '--network', self.bench['harness'].get('docker_network', 'bridge'),
                image, 'sleep', 'infinity']

    def solver_cli(self, name, task, arm, model, run_id=None):
        """`docker exec` of the agent: `codex exec` with OpenRouter as its provider (evals/codex.py), through the
        run's pass-through when there is one (`openrouter_proxy`), its calls tagged with `run_id`. The exec passes
        OPENROUTER_API_KEY, and a memory arm's gateway token, by name from the caller's environment, no other."""
        proxy = getattr(self, 'proxy', None)
        via = (proxy['base_url'], {or_proxy.RUN_HEADER: run_id}) if proxy and run_id else ()
        cli = ['docker', 'exec', '-i', '-e', 'OPENROUTER_API_KEY', '-w', '/testbed', name, '/opt/codex/bin/codex', 'exec',
               '--ignore-user-config', '--ignore-rules', '--ephemeral', '--skip-git-repo-check', '--json',
               '--dangerously-bypass-approvals-and-sandbox', *codex.agent_args(model, *via),
               '-c', 'web_search="disabled"', '-o', '/tmp/scb-final.txt']
        if arm.get('memory'):
            cli[3:3] = ['-e', 'SCB_MEMORY_TOKEN']
            cli += ['-c', f'mcp_servers.memory.url={json.dumps(arm["serve"]["url"])}',
                    '-c', 'mcp_servers.memory.required=true',
                    '-c', 'mcp_servers.memory.bearer_token_env_var="SCB_MEMORY_TOKEN"',
                    '-c', f'mcp_servers.memory.http_headers={{"X-SCB-Task"={json.dumps(task)}}}']
        return cli

    def run_task(self, task, arm, model, customer, run):
        try:
            return self._run_task(task, arm, model, customer, run)
        except (subprocess.TimeoutExpired, OSError, json.JSONDecodeError) as exc:
            # A transport/filesystem failure must produce an explicit missing score, not abort
            # the entire paired session. Saved predictions still resume without another solver.
            raise InfraError(f'{type(exc).__name__}: {str(exc)[:300]}') from exc

    def _run_task(self, task, arm, model, customer, run):
        data = self.tasks[task]
        directory = Path(self.session_dir)/'traces'/arm['name']/f'run{run}'/task
        directory.mkdir(parents=True, exist_ok=True)
        if (directory/'agent.json').exists():
            agent = json.loads((directory/'agent.json').read_text())
            prediction = json.loads((directory/'prediction.json').read_text())[task]
            return self.graded_fields(task, arm, prediction, directory, agent)
        if not codex.is_agent(model):
            raise SystemExit(f"no new attempt with {model.get('name') or model['llm']}: the solver is Codex through OpenRouter "
                             "(a `harness: codex` model); a recorded sign-in attempt is only graded again")
        image = self.image(task)
        repaired = self.base_image(task, image)   # None for every task but those `repair_base` lists
        if cmd(['docker', 'image', 'inspect', image]).returncode:
            pull_image(image, self.bench['harness'].get('image_auth_wait_s', 0))
        image_info = json.loads(cmd(['docker', 'image', 'inspect', image]).stdout)[0]
        image_id = image_info['Id']
        solver_path = '/opt/codex/codex-path:/opt/conda/envs/testbed/bin:/opt/conda/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin'
        if self.bench['harness'].get('preserve_image_path'):
            solver_path = toolchain_path(image_info)
        name = 'scb-'+uuid.uuid4().hex[:16]
        start = time.time()
        if cmd(self.container_args(name, image, solver_path)).returncode:
            raise InfraError('Cannot start solver container')
        try:
            if self.bench['harness'].get('preserve_image_path'):
                configure_toolchain_path(name, solver_path)
            head = cmd(['docker', 'exec', name, 'git', '-C', '/testbed', 'rev-parse', 'HEAD']).stdout.strip()
            image_head = head
            if head != data['base_commit'] and self.bench['harness'].get('reset_to_base'):
                # Official base-task images can include environment-repair commits.
                # Historical generation uses exactly the published source revision.
                reset = cmd(['docker', 'exec', name, 'git', '-C', '/testbed', 'reset', '--hard', data['base_commit']])
                if reset.returncode:
                    fetched = cmd(['docker', 'exec', name, 'git', '-C', '/testbed', 'fetch', '--depth', '1',
                                   'https://github.com/'+data['repo']+'.git', data['base_commit']], timeout=600)
                    if fetched.returncode:
                        raise InfraError(f'Cannot fetch published historical base: {fetched.stderr[-300:]}')
                    reset = cmd(['docker', 'exec', name, 'git', '-C', '/testbed', 'reset', '--hard', data['base_commit']])
                    if reset.returncode:
                        raise InfraError(f'Cannot restore historical base: {reset.stderr[-300:]}')
                cleaned = cmd(['docker', 'exec', name, 'git', '-C', '/testbed', 'clean', '-fd'])
                if cleaned.returncode:
                    raise InfraError('Cannot clean historical source checkout')
                head = cmd(['docker', 'exec', name, 'git', '-C', '/testbed', 'rev-parse', 'HEAD']).stdout.strip()
            if head != data['base_commit']:
                raise InfraError(f'Image base mismatch: expected {data["base_commit"]}, got {head}')
            setup = cmd(['docker', 'exec', name, 'bash', '-lc',
                'set -e; cd /testbed; rm -rf .git; git init -q; git add -A; '
                'git -c user.name=benchmark -c user.email=benchmark@local commit -qm snapshot'])
            if setup.returncode:
                raise InfraError(f'Cannot prepare history-free checkout: {setup.stderr[-300:]}')
            prompt = PROMPT.format(**data, memory_scope=' and the supplied historical memory' if arm.get('memory') else '',
                                   memory_note=memory_note(arm))
            (directory/'prompt.txt').write_text(prompt)
            run_id = f'{task}~{arm["name"]}~run{run}~{uuid.uuid4().hex[:12]}'
            cli = self.solver_cli(name, task, arm, model, run_id)
            agent_env = codex.agent_env(os.environ)
            if codex.shim(model):   # Codex needs a key to send; the shim takes none, and the real one stays out
                agent_env[keys.ONLY] = SHIM_KEY
            if arm.get('memory'):
                agent_env['SCB_MEMORY_TOKEN'] = memory_token(arm)
            timed_out = False
            try:
                result = cmd(cli+['-'], input=prompt, env=agent_env, timeout=self.bench['harness']['timeout_s'])
                stdout, stderr, returncode = result.stdout, result.stderr, result.returncode
            except subprocess.TimeoutExpired as exc:
                timed_out = True
                stdout = exc.stdout or b''; stderr = exc.stderr or b''; returncode = 124
                if isinstance(stdout, bytes): stdout = stdout.decode(errors='replace')
                if isinstance(stderr, bytes): stderr = stderr.decode(errors='replace')
                cmd(['docker', 'exec', name, 'pkill', '-TERM', '-f', '/opt/codex/bin/codex'])
            events = []
            for line in stdout.splitlines():
                try: events.append(strip_reasoning(json.loads(line)))
                except json.JSONDecodeError: pass
            (directory/'trajectory.jsonl').write_text(''.join(json.dumps(e)+'\n' for e in events))
            (directory/'stderr.txt').write_text(stderr)
            usage = next((e['usage'] for e in reversed(events) if e.get('type') == 'turn.completed'), {})
            if not events or (returncode != 0 and not any(e.get('type') == 'item.completed' for e in events)):
                raise InfraError(f'Codex failed before acting: {stderr[-300:]} {stdout[-300:]}')
            cmd(['docker', 'exec', name, 'git', '-C', '/testbed', 'add', '-N', '.'])
            patch = cmd(['docker', 'exec', name, 'git', '-C', '/testbed', 'diff', '--binary', 'HEAD']).stdout
            (directory/'patch.diff').write_text(patch)
            final = cmd(['docker', 'exec', name, 'cat', '/tmp/scb-final.txt']).stdout
            (directory/'final.txt').write_text(final)
        finally:
            cmd(['docker', 'rm', '-f', name])
        prediction = {'instance_id': task, 'model_name_or_path': model['llm'], 'model_patch': patch}
        (directory/'prediction.json').write_text(json.dumps({task: prediction}, indent=2)+'\n')
        estimate = codex.cost(codex.usage_of(events) or usage, model.get('price'))
        if codex.shim(model):
            refused = self.refused(run_id)
            if refused:   # the shim paused for the usage window (or failed): not the agent's outcome
                raise InfraError(f'the claude -p shim refused {refused} of this attempt\'s calls (HTTP 429/5xx: '
                                 'usage window paused); run it again after the reset', kind='rate_limit')
        billed = self.charges(run_id, directory)
        agent = {'usage': usage, 'timed_out': timed_out, 'returncode': returncode, **codex.setup(model),
                 'cost_usd': billed['cost'] if billed else estimate, 'cost_tokens_usd': estimate,
                 **({'openrouter': billed, 'cost_basis': "OpenRouter's charge for each call (usage.cost), logged by "
                     'evals/or_proxy.py'} if billed else {}),
                 'service_error': terminal_solver_error(events, returncode),
                 'image_id': image_id, 'image_head': image_head, 'solver_base_commit': head,
                 **({'image_repair': repaired} if repaired else {}),
                 'solver_s': time.time()-start,
                 'steps': sum(e.get('type') == 'item.completed' and e.get('item', {}).get('type') in
                              {'command_execution', 'mcp_tool_call'} for e in events)}
        if codex.shim(model) and billed:
            agent['cost_basis'] = ("Claude Code's API-equivalent cost for each call (the shim's usage.cost), logged by "
                                   'evals/or_proxy.py; the subscription bills none of it')
        (directory/'agent.json').write_text(json.dumps(agent, indent=2)+'\n')
        return self.graded_fields(task, arm, prediction, directory, agent)

    def refused(self, run_id):
        """How many of a run's calls the pass-through got no reply for (HTTP 429 or 5xx, or none at all)."""
        proxy = getattr(self, 'proxy', None)
        if not proxy or not proxy['log'].exists():
            return 0
        n = 0
        for line in proxy['log'].read_text().splitlines():
            try:
                r = json.loads(line)
            except json.JSONDecodeError:
                continue
            if r.get('run') == run_id and r.get('http') != 200:
                n += 1
        return n

    def charges(self, run_id, directory):
        """What OpenRouter charged for one agent run, from the pass-through's log; its calls are copied beside the
        trace. None without a pass-through, or when a call's charge is missing (a stream cut off): the row then
        falls back to tokens at list price."""
        proxy = getattr(self, 'proxy', None)
        if not proxy:
            return None
        rows = []
        if proxy['log'].exists():
            for line in proxy['log'].read_text().splitlines():
                try:
                    r = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if r.get('run') == run_id:
                    rows.append(r)
        (directory/'openrouter.jsonl').write_text(''.join(json.dumps(r)+'\n' for r in rows))
        got = or_proxy.charges(str(proxy['log']), run_id)
        if not got['calls'] or got['missing']:
            return None
        got['cache_control'] = proxy['cache']
        return got

    def docker_answers(self):
        """Whether Docker answers now: a grade that ran no test while Docker was down is infrastructure."""
        return not cmd(['docker', 'info']).returncode

    def graded_fields(self, task, arm, prediction, directory, agent):
        # A grader retry/resume reuses the exact saved prediction, never a fresh solver attempt.
        if agent.get('service_error'):
            raise InfraError(f'Codex service failure (partial prediction preserved): {agent["service_error"]}')
        grade_start = time.time()
        report = self.grade(task, prediction, directory)
        error = report.get('error')
        unrunnable = None
        if error and error not in {'No patch', 'Patch failed'}:
            unrunnable = patch_left_no_tests(task, report, directory)
            if not unrunnable or not self.docker_answers():
                raise InfraError(f'Grader infrastructure error: {error}')
        (directory/'finished.json').write_text(json.dumps({'resolved': bool(report.get('resolved'))})+'\n')
        # Release an image only after every configured arm has finished this task/repeat.
        # (a repaired image stays: pulled again, it would be the published one until repaired again)
        if self.bench['harness'].get('release_paired_images') and task not in self.repairs():
            pair = [Path(self.session_dir)/'traces'/a/directory.parent.name/task/'finished.json'
                    for a in getattr(self, 'release_arms', ('none', 'goals-aip'))]
            if all(p.exists() for p in pair):
                cmd(['docker', 'image', 'rm', 'jiayuanz3/swecontextbench:'+task.replace('__', '.').lower()])
        return {'attrs': {'repo': self.tasks[task]['repo'], 'image': agent['image_id']},
                'metrics': {'resolved': float(bool(report.get('resolved')))},
                'grader': {'kind': 'upstream execution; FAIL_TO_PASS + PASS_TO_PASS',
                           'report': R.rel(directory/'grader.json'),
                           **({'unresolved_because': UNRUNNABLE_REASON, 'tests_before_patch': unrunnable}
                              if unrunnable else {})},
                'tokens_in': agent['usage'].get('input_tokens'), 'tokens_out': agent['usage'].get('output_tokens'),
                'cost_usd': agent['cost_usd'] if 'cost_usd' in agent else usage_cost(agent['usage']),
                'steps': agent['steps'],
                'latency_s': round(agent['solver_s']+time.time()-grade_start, 2), 'trace': R.rel(directory/'trajectory.jsonl'),
                'error': 'agent time budget exhausted' if agent['timed_out'] else error,
                'setup': {'harness': 'Codex', 'version': VERSION, 'reasoning_effort': agent.get('reasoning_effort', 'medium'),
                          **{k: agent[k] for k in ('provider', 'agent', 'cost_basis') if k in agent},
                          'agent_returncode': agent['returncode'], 'memory': bool(arm.get('memory')),
                          'grader_s': round(time.time()-grade_start, 2)}}

    def grade(self, task, prediction, directory):
        self.base_image(task, self.image(task))   # a listed task's grader finds its repaired image; others: nothing
        # Run in a child process so upstream prints and global state are isolated per task.
        script = ('import json,sys; from pathlib import Path; '
                  'from swebench_memory.harness.run_evaluation import evaluate_instance; '
                  'instance=json.load(open(sys.argv[1])); pred=json.load(open(sys.argv[2])); '
                  'result=evaluate_instance(instance,pred[instance["instance_id"]],sys.argv[3],'
                  'Path(sys.argv[4]),remove_instance_image=False,ensure_patch=True); '
                  'Path(sys.argv[5]).write_text(json.dumps(result,indent=2))')
        tag = 'scb-'+uuid.uuid4().hex[:12]
        # Upstream subprocess timeouts can leave docker-run containers alive. Label only this
        # grader's containers so cleanup cannot stop another task running in parallel.
        with tempfile.TemporaryDirectory(prefix='scb-grade-') as helpers:
            docker = shutil.which('docker')
            wrapper = Path(helpers)/'docker'
            wrapper.write_text(f'#!{sys.executable}\nimport os,sys\na=sys.argv[1:]\n'
                               f'if a and a[0]=="run": a[1:1]=["--label", "scb.grade={tag}"]\n'
                               f'os.execv({docker!r}, [{docker!r}]+a)\n')
            wrapper.chmod(0o700)
            env = {**os.environ, 'PYTHONPATH': str(VENDOR), 'DOCKER_DEFAULT_PLATFORM': 'linux/amd64',
                   'PATH': helpers+os.pathsep+os.environ['PATH']}
            try:
                result = cmd([sys.executable, '-c', script, self.case_dir/f'{task}.json',
                              directory/'prediction.json', tag, directory/'verifier',
                              directory/'grader.json'], env=env, timeout=5400)
            finally:
                remaining = cmd(['docker', 'ps', '-aq', '--filter', f'label=scb.grade={tag}']).stdout.split()
                if remaining:
                    cmd(['docker', 'rm', '-f', *remaining])
        (directory/'grader.stdout.txt').write_text(result.stdout)
        (directory/'grader.stderr.txt').write_text(result.stderr)
        if result.returncode or not (directory/'grader.json').exists():
            raise InfraError(f'Grader crashed: {result.stderr[-500:]}')
        return json.loads((directory/'grader.json').read_text())
