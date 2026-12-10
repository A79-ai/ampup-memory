"""Generic memory given the same graded runs on the 2026-10-31 frozen ALFWorld protocol: Claude Haiku 5.5 with no
memory, with memstore's learned advice, and with OpenViking's own learned experiences, on the Claude Code subscription.

A copy of ../2026-11-02-teacher-only/harness/run.py (itself ../2026-11-02-sonnet-sub/harness/run.py, the frozen
evaluation-v2/run.py cut to its no-memory arm, with the frozen run's memory delivery put back), on all 134
valid_unseen games:
- `none`: nothing retrieved;
- `learned`: memstore's advice as the frozen memstore arm served it: for the 58 games its router advised, the text it
  returned for the game's family (advice/learned/<family>.txt, byte for byte what its traces record, copied from the
  teacher-only run); the other 76 games, nothing, as in the frozen run;
- `openviking-learned`: OpenViking 0.4.23's own trainer's experiences, learned from the same 120 graded training
  attempts memstore learned from (harness/ov_records.py, evals/builds/openviking_train.py), rendered for each game by
  OpenViking's own retrieval and cut to the frozen protocol's 3,500-character memory budget (harness/ov_render.py:
  advice/openviking-learned/<task_id, / as __>.txt; a game with no experience kept gets nothing).
Every arm's memory goes in the same place: appended to the agent prompt after the frozen run's MEMORY_PREFIX.
What is unchanged from the frozen protocol: the manifest's games and order, the agent prompt (sha256 93afe0a8...),
the message layout (system prompt, then the initial observation, then alternating replies and observations), the
Action-line parser, the format-error rule, the 50-decision cap, max_tokens 4096, the official `won` flag, the env
worker (sha256 d5236503...) and the bounded scheduler (dispatch.py, sha256 5f5761ee...). What differs:
- model `anthropic/claude-haiku-5.5`, answered by `claude -p --model claude-haiku-5-5` through the shim, at the frozen
  manifest's medium effort (as ../2026-11-02-sonnet-sub; the teacher-only run used high);
- no budget gateway and no memstore server: every arm's memory is read from files;
- the shim ignores the request's `max_tokens` and `reasoning`: the cap is the shim's `--max-output-tokens` (start it
  with 4096) and the effort is the request's `reasoning_effort`, which this runner sends as well;
- the shim always answers finish_reason "stop"; a reply its log marks `capped` (cut at the output cap) is treated as
  finish_reason "length", i.e. a format error, as the original runner did;
- cost is the API-equivalent cost Claude Code reports for each call, read from the shim's log by the call's
  X-Evals-Run tag; the subscription bills none of it;
- a shim refusal for subscription usage (HTTP 429) stops the attempt as `budget_stopped` (the gateway's 402 was the
  same), and --resume-infrastructure also resumes 429/503/timeout interruptions by the original exact replay.

    python3 harness/alfworld/openviking-learned/run.py valid_unseen --arm openviking-learned \\
        --workers 4 --shim-log harness/alfworld/openviking-learned/out/shim.jsonl
    python3 harness/alfworld/openviking-learned/run.py export

The container is the one ../2026-11-02-sonnet-sub's preflight checked (same image id, asserted).
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import threading
import time
import urllib.error
import urllib.request

HARNESS = Path(__file__).resolve().parent
REPO = HARNESS.parent   # harness/alfworld
SHARED = REPO / 'shared'   # the files every arm shares (prompt, worker, scheduler, frozen game cohorts)
# Traces, rows and pre-rendered advice/ go here (default: <arm folder>/out).
OUT = Path(os.environ.get('ALFWORLD_OUT', HARNESS / 'out')).resolve()
# The frozen AmpUp run's final memstore rows and traces (memstore.jsonl, traces.tar.gz), as
# the frozen run's final rows and traces (ALFWORLD_FROZEN_DIR).
FROZEN = Path(os.environ.get('ALFWORLD_FROZEN_DIR', REPO / 'offline' / 'out' / 'results' / 'alfworld' / '2026-10-31-frozen')).resolve()
sys.path.insert(0, str(HARNESS))
sys.path.insert(0, str(SHARED))
sys.path.insert(0, str(REPO.parent / 'common'))   # harness/common: the shared evals package
from dispatch import bounded_run  # noqa: E402  (the archived scheduler, unchanged)

IMAGE = 'alfworld-eval:aaba687-py311'
CONTAINER = 'alfworld-eval-20261102'
SPLIT = 'valid_unseen'
ARMS = ('none', 'learned', 'openviking-learned')
MODEL = 'anthropic/claude-haiku-5.5'
ANSWERED_BY = 'claude-haiku-5-5'
SESSION = '2026-11-04-openviking-learned'
EFFORT = 'medium'   # the frozen manifest's, as ../2026-11-02-sonnet-sub (the teacher-only run used high)
# A run folder whose preflight checked this image (run-config.json + preflight.json); unset skips the check.
CHECKED = Path(os.environ['ALFWORLD_CHECKED_DIR']) if os.environ.get('ALFWORLD_CHECKED_DIR') else None
# The frozen evaluation-v2/run.py's MEMORY_PREFIX, put before any retrieved memory.
MEMORY_PREFIX = ('Relevant memories from earlier training attempts follow. They may contain mistakes; follow the '
                 'current goal and environment feedback.\n\n')
# Archived bytes this copy must run with (the frozen manifest's own hashes where it has them).
PINNED = {'frozen-splits.json': '0d17d7c471890e9376f0b032da96296a585cc2f6b8af704e98216bfc8b6991fb',
          'agent-prompt.txt': '93afe0a8e2244e0d6e47dcd7d3fa0441c097b8ddf5b226b029760206f5086b3b',
          'env_worker.py': 'd5236503c23b239b99d18e68dc55b597aff52cd92bbfb11e11bae35069f56f82',
          'dispatch.py': '5f5761ee452fb04e572c58b72333c73fc172f387d2a8844004b44ac6b5cc7db0'}
RESUMABLE = re.compile(r'^(HTTPError: HTTP Error (429|502|503)|URLError|TimeoutError|RemoteDisconnected|'
                       r'ConnectionResetError|socket\.timeout)')


def sha(data):
    return hashlib.sha256(data if isinstance(data, bytes) else data.read_bytes()).hexdigest()


def save(path, data):
    temp = path.with_suffix('.tmp')
    temp.write_text(json.dumps(data, indent=2) + '\n')
    temp.replace(path)


def post(url, body, tag):
    request = urllib.request.Request(url + '/v1/chat/completions', data=json.dumps(body).encode(),
        headers={'Content-Type': 'application/json', 'X-Run-Tag': tag, 'X-Evals-Run': tag})
    with urllib.request.urlopen(request, timeout=330) as response:
        return json.load(response)


class Env:
    def __init__(self, log):
        self.err = log.open('a')
        self.proc = subprocess.Popen(['docker', 'exec', '-i', CONTAINER, 'python', '/work/evaluation-v2/env_worker.py'],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.err, text=True, bufsize=1)

    def ask(self, obj):
        self.proc.stdin.write(json.dumps(obj) + '\n')
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError('Environment process exited')
        data = json.loads(line)
        if 'error' in data:
            raise RuntimeError(data['error'])
        return data

    def close(self):
        self.proc.stdin.close()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.terminate()
            self.proc.wait(timeout=10)
        self.err.close()


class ShimLog:
    """The shim's call log (JSON lines), read as it grows and indexed by each call's X-Evals-Run tag. The shim writes a
    call's line before it answers, so the line is there when the reply arrives."""

    def __init__(self, path):
        self.path, self.offset, self.by_run, self.lock = Path(path), 0, {}, threading.Lock()

    def get(self, run, wait=10):
        deadline = time.time() + wait
        while True:
            with self.lock:
                if self.path.exists():
                    with self.path.open('rb') as f:
                        f.seek(self.offset)
                        chunk = f.read()
                    end = chunk.rfind(b'\n') + 1
                    for line in chunk[:end].splitlines():
                        if line.strip():
                            rec = json.loads(line)
                            if rec.get('run'):
                                self.by_run.setdefault(rec['run'], []).append(rec)
                    self.offset += end
                found = self.by_run.get(run)
            if found:
                if len(found) != 1:
                    raise RuntimeError(f'{len(found)} shim log lines for one call: {run}')
                return found[0]
            if time.time() > deadline:
                raise RuntimeError(f'No shim log line for {run} in {self.path}')
            time.sleep(0.2)


def advised_games():
    """The valid_unseen games the frozen memstore arm gave advice: {task_id: family}."""
    rows = [json.loads(line) for line in (FROZEN / 'memstore.jsonl').open()]
    return {r['task']: r['attrs']['family'] for r in rows if r['attrs']['advice_delivered']}


ADVISED = {}


def advice_file(task, arm):
    """What the arm serves the game, or None: nothing (`none`); memstore's frozen advice for the game's family where
    the frozen memstore arm advised the game (`learned`); OpenViking's experiences rendered for the game, if any were
    kept (`openviking-learned`)."""
    if arm == 'none':
        return None
    if arm == 'learned':
        if not ADVISED:
            ADVISED.update(advised_games())
        family = ADVISED.get(task['task_id'])
        return OUT / 'advice' / 'learned' / f'{family}.txt' if family else None
    path = OUT / 'advice' / 'openviking-learned' / (task['task_id'].replace('/', '__') + '.txt')
    return path if path.exists() else None


def one(task, arm, settings, out, shim_url, shim_log, recover=False):
    ARM = arm
    tag = hashlib.sha256((task['split'] + ':' + task['task_id'] + ':' + ARM + ':0').encode()).hexdigest()[:16]
    path = out / 'traces' / f'{tag}.json'
    existing = None
    if path.exists():
        existing = json.loads(path.read_text())
        if existing['status'] in ('success', 'failure'):
            return existing
        if not (recover and existing['status'] in ('infrastructure_error', 'budget_stopped') and
                RESUMABLE.match(existing.get('error', ''))):
            raise RuntimeError('Unresolved attempt exists; no silent retry: ' + tag)
        (out / 'infrastructure-pauses').mkdir(exist_ok=True)
        shutil.copyfile(path, out / 'infrastructure-pauses' / f'{tag}.{time.time_ns()}.json')
    record = existing or {'id': tag, 'task_id': task['task_id'], 'split': task['split'], 'family': task['family'],
              'arm': ARM, 'model': settings['model'], 'repeat': 0, 'status': 'running', 'steps': [],
              'usage_cost_usd': 0, 'cost_basis': settings['cost_basis'], 'started_at': time.time()}
    if existing is not None:
        record.setdefault('recoveries', []).append({'resumed_at': time.time(),
            'previous_ended_at': record.pop('ended_at'), 'previous_error': record.pop('error'),
            'previous_status': record['status'], 'completed_decisions': len(record['steps']),
            'method': 'exact observation-checked replay; reuse prior model replies'})
        record['status'] = 'running'
    env = None
    try:
        env = Env(out / 'traces' / f'{tag}.environment.log')
        state = env.ask({'op': 'load', 'path': '/work/' + task['path']})
        assert not state['won']
        if existing is not None:
            assert record['initial_observation'] == state['observation'], 'Recovery initial observation changed'
        record['initial_observation'] = state['observation']
        record['task'] = state['observation'].split('Your task is to:')[-1].strip()
        if existing is None:
            start = time.time()
            advice = advice_file(task, ARM)
            record['retrieval'] = ({'advice': None} if advice is None else   # nothing served to this game
                                   {'advice': advice.read_text(), 'file': advice.relative_to(OUT).as_posix(),
                                    'sha256': sha(advice)})
            record['retrieval_seconds'] = time.time() - start
        memory = record['retrieval']['advice'] or ''
        assert len(memory) <= settings['memory_max_characters']
        prompt = (SHARED / 'agent-prompt.txt').read_text()
        if memory:
            prompt += '\n\n' + MEMORY_PREFIX + memory
        prompt_hash = hashlib.sha256(prompt.encode()).hexdigest()
        if existing is not None:
            assert record['system_prompt_sha256'] == prompt_hash, 'Recovery prompt changed'
        record['system_prompt_sha256'] = prompt_hash
        messages = [{'role': 'system', 'content': prompt}, {'role': 'user', 'content': state['observation']}]
        if existing is not None:
            for prior in record['steps']:
                if not prior.get('format_error'):
                    state = env.ask({'op': 'step', 'action': prior['action']})
                    assert all(state[k] == prior[k] for k in ('observation', 'won', 'done')), 'Recovery replay diverged'
                messages.extend([{'role': 'assistant', 'content': prior['reply']},
                                 {'role': 'user', 'content': prior['observation']}])
            record['recoveries'][-1]['replay_verified'] = True
        save(path, record)
        for step in range(len(record['steps']), settings['max_decisions']):
            start = time.time()
            # unique per call: a decision asked again after a recovery gets its own tag (and shim log line)
            recovered = len(record.get('recoveries', []))
            run_tag = f"eval/{task['split']}/{ARM}/{tag}/step-{step + 1}" + (f'/recovery-{recovered}' if recovered else '')
            answer = post(shim_url, {'model': settings['model'], 'messages': messages,
                'max_tokens': settings['max_output_tokens'], 'reasoning': {'effort': settings['reasoning_effort']},
                'reasoning_effort': settings['reasoning_effort']}, run_tag)
            seconds = time.time() - start
            call = shim_log.get(run_tag)
            if call.get('answered_by') != ANSWERED_BY or call.get('model') != settings['model']:
                raise RuntimeError(f"Call answered by {call.get('answered_by')} for {call.get('model')}: {run_tag}")
            if call.get('usd') is None:
                raise RuntimeError('Shim logged no cost for ' + run_tag)
            usage = dict(answer['usage'], cost=call['usd'], cached_tokens=call['cached'],
                         cache_write_tokens=call['cache_write'])
            record['usage_cost_usd'] += call['usd']
            choice = answer['choices'][0]
            finish = 'length' if call.get('capped') else choice.get('finish_reason')
            content = choice['message'].get('content') or ''
            match = re.search(r'^Action:\s*(.+?)\s*$', content, re.M | re.I)
            action = match.group(1).strip().strip('`') if match else None
            stepdata = {'step': step + 1, 'reply': content, 'action': action, 'usage': usage,
                        'generation_id': answer.get('id'), 'run_tag': run_tag, 'finish_reason': finish,
                        'shim': {k: call.get(k) for k in ('at', 'answered_by', 'secs', 'cache', 'windows', 'overage',
                                                           'capped', 'usd_estimated', 'runaway') if k in call},
                        'model_seconds': seconds}
            messages.append({'role': 'assistant', 'content': content})
            if not action or finish == 'length':
                observation = 'No action executed. Reply with exactly one complete Action: line containing a command.'
                stepdata.update(observation=observation, format_error=True)
            else:
                state = env.ask({'op': 'step', 'action': action})
                observation = state['observation']
                stepdata.update(state)
            record['steps'].append(stepdata)
            messages.append({'role': 'user', 'content': observation})
            save(path, record)
            if state['won']:
                record['status'] = 'success'
                break
            if state['done']:
                record['status'] = 'failure'
                break
        else:
            record['status'] = 'failure'
    except Exception as exc:
        record['status'] = 'budget_stopped' if isinstance(exc, urllib.error.HTTPError) and exc.code in (402, 429) \
            else 'infrastructure_error'
        record['error'] = f'{type(exc).__name__}: {exc}'[:500]
    finally:
        if env:
            env.close()
        record['ended_at'] = time.time()
        save(path, record)
    print(json.dumps({k: record[k] for k in ('id', 'split', 'arm', 'family', 'status')} |
                     {'steps': len(record['steps']), 'api_equivalent_usd': round(record['usage_cost_usd'], 6)}),
          flush=True)
    return record


def validate():
    for name, digest in PINNED.items():
        assert sha(SHARED / name) == digest, name
    manifest = json.loads((SHARED / 'frozen-splits.json').read_text())
    assert len(manifest['splits'][SPLIT]) == 134
    return manifest


def settings_of(manifest):
    return {'model': MODEL, 'answered_by': ANSWERED_BY, 'arms': list(ARMS), 'split': SPLIT, 'session': SESSION,
            'max_decisions': manifest['max_decisions'], 'max_output_tokens': manifest['max_output_tokens'],
            'reasoning_effort': EFFORT, 'temperature': manifest['temperature'],
            'memory_max_characters': manifest['memory_max_characters'], 'memory_prefix': MEMORY_PREFIX,
            'advice_sha256': {p.relative_to(OUT).as_posix(): sha(p) for p in sorted(OUT.glob('advice/*/*.txt'))},
            'prompt_sha256': PINNED['agent-prompt.txt'],
            'cost_basis': 'API-equivalent cost Claude Code reports per claude -p call (evals/claude_shim.py log); '
                          'the Claude Code subscription billed none of it; not an OpenRouter or provider charge',
            'transport': 'evals/claude_shim.py: claude -p --model claude-haiku-5-5 --effort <reasoning_effort>, '
                         'no tools, no settings; output capped by the shim (--max-output-tokens)'}


def container_ready():
    image = subprocess.check_output(['docker', 'image', 'inspect', '-f', '{{.Id}}', IMAGE], text=True).strip()
    running = subprocess.run(['docker', 'inspect', '-f', '{{.State.Running}} {{.Image}}', CONTAINER],
                             capture_output=True, text=True)
    if running.returncode:
        subprocess.run(['docker', 'run', '-d', '--platform', 'linux/amd64', '--network', 'none', '--name', CONTAINER,
                        IMAGE], check=True, stdout=subprocess.DEVNULL)
    else:
        state, used = running.stdout.split()
        assert used == image, f'{CONTAINER} runs {used}, not the current {IMAGE} ({image}); remove it and rerun'
        if state != 'true':
            subprocess.run(['docker', 'start', CONTAINER], check=True, stdout=subprocess.DEVNULL)
    return image


def frozen_baseline():
    """The Haiku run's no-memory valid_unseen traces, read from its committed archive (read only)."""
    with tarfile.open(FROZEN / 'traces.tar.gz') as tar:
        traces = [json.load(tar.extractfile(m)) for m in tar.getmembers() if m.isfile() and m.name.endswith('.json')]
    return {t['task_id']: t for t in traces if t.get('arm', 'baseline') == 'baseline' and t.get('split') == SPLIT}


def preflight(manifest, out):
    """No model calls: every manifest game loads, each valid_unseen game's initial observation equals the Haiku run's,
    and the Haiku no-memory trajectories replay step for step to the same observations, won and done flags."""
    baseline = frozen_baseline()
    env = Env(out / 'preflight.environment.log')
    checks, replayed = [], 0
    try:
        for tasks in manifest['splits'].values():
            for task in tasks:
                state = env.ask({'op': 'load', 'path': '/work/' + task['path']})
                assert 'Your task is to:' in state['observation'] and not state['won']
                check = {'task_id': task['task_id'], 'split': task['split'], 'load_ok': True}
                if task['split'] == SPLIT:
                    old = baseline[task['task_id']]
                    check['initial_observation_matches_haiku_run'] = state['observation'] == old['initial_observation']
                    assert check['initial_observation_matches_haiku_run'], task['task_id']
                    for s in old['steps']:
                        if s.get('format_error'):
                            continue
                        state = env.ask({'op': 'step', 'action': s['action']})
                        assert all(state[k] == s[k] for k in ('observation', 'won', 'done')), (task['task_id'], s['step'])
                        replayed += 1
                    check['haiku_replay_steps_verified'] = sum(not s.get('format_error') for s in old['steps'])
                    check['haiku_replay_won'] = bool(old['steps'][-1].get('won'))
                checks.append(check)
    finally:
        env.close()
    result = {'checks': checks, 'paid_calls': 0, 'games_loaded': len(checks),
              'valid_unseen_initial_observations_matching': sum(c.get('initial_observation_matches_haiku_run', False)
                                                                 for c in checks),
              'haiku_steps_replayed_identically': replayed,
              'haiku_wins_reproduced': sum(c.get('haiku_replay_won', False) for c in checks)}
    save(out / 'preflight.json', result)
    print(json.dumps({k: v for k, v in result.items() if k != 'checks'}), flush=True)


def latency(trace):
    elapsed = trace['ended_at'] - trace['started_at']
    paused = sum(r['resumed_at'] - r['previous_ended_at'] for r in trace.get('recoveries', []))
    seconds = [s.get('model_seconds') for s in trace['steps']]
    return {'wall_s': elapsed, 'review_pause_s': paused, 'active_s': elapsed - paused,
            'actor_requests_s': sum(seconds) if all(v is not None for v in seconds) else None,
            'retrieval_s': trace.get('retrieval_seconds')}


def export(manifest, out):
    """Result rows in the frozen baseline.jsonl's format, one per finished attempt, to <out>/<arm>.jsonl."""
    for arm in ARMS:
        export_arm(manifest, out, arm)


def export_arm(manifest, out, ARM):
    from evals import results as R
    settings = settings_of(manifest)
    tasks = {t['task_id']: t for t in manifest['splits'][SPLIT]}
    rows = []
    for p in sorted((out / 'traces').glob('*.json')):
        trace = json.loads(p.read_text())
        if trace['arm'] != ARM:
            continue
        if trace['status'] not in ('success', 'failure'):
            print(f"skipped {p.name}: {trace['status']}", file=sys.stderr)
            continue
        assert (trace['status'] == 'success') == bool(trace['steps'][-1].get('won'))
        task = tasks[trace['task_id']]
        timings = latency(trace)
        row = R.row(benchmark='alfworld', split=SPLIT, task=trace['task_id'], unit=task['group'], arm=ARM,
                    model=settings['model'], run=trace['repeat'], session=SESSION,
                    metrics={'success': int(trace['status'] == 'success'),
                             'wall_s_including_review_pauses': timings['wall_s'],
                             'review_pause_s': timings['review_pause_s'],
                             'actor_request_s': timings['actor_requests_s'], 'retrieval_s': timings['retrieval_s'],
                             'no_op_feedback': sum('Nothing happens' in s['observation'] for s in trace['steps']),
                             'format_errors': sum(bool(s.get('format_error')) for s in trace['steps'])},
                    attrs={'family': trace['family'], 'scene_id': task['group'].rsplit('-', 1)[-1],
                           'advice_delivered': bool(trace['retrieval']['advice']), 'phase': 'final',
                           'infrastructure_recoveries': len(trace.get('recoveries', []))},
                    build=None, grader={'kind': 'official environment won flag', 'model': None},
                    cost_usd=sum(s['usage']['cost'] for s in trace['steps']),
                    tokens_in=sum(s['usage']['prompt_tokens'] for s in trace['steps']),
                    tokens_out=sum(s['usage']['completion_tokens'] for s in trace['steps']),
                    steps=len(trace['steps']), latency_s=timings['active_s'], retries=0,
                    trace=p.relative_to(REPO).as_posix() if p.is_relative_to(REPO) else str(p),
                    setup={'reasoning_effort': settings['reasoning_effort'],
                           'max_output_tokens': settings['max_output_tokens'],
                           'max_decisions': settings['max_decisions'], 'cost_basis': settings['cost_basis'],
                           'latency_basis': 'episode wall time minus documented review pauses; includes environment '
                                            'and local contention',
                           'context_max_characters': 0 if ARM == 'none' else settings['memory_max_characters'],
                           'retry_policy': 'reviewed replay resumes the same attempt; no completed outcome is replaced',
                           'transport': settings['transport'],
                           'protocol': f'2026-10-31-frozen protocol, generic-memory comparison, arm {ARM}'},
                    source={'importer': (HARNESS / 'run.py').relative_to(REPO).as_posix(),
                            'trace_sha256': sha(p)})
        bad = R.validate(row)
        assert not bad, bad
        rows.append(row)
    rows.sort(key=lambda r: (r['task'], r['run'], r['model']))
    (out / f'{ARM}.jsonl').write_text(''.join(json.dumps(r) + '\n' for r in rows))
    print(json.dumps({'arm': ARM, 'rows': len(rows), 'successes': sum(r['metrics']['success'] for r in rows),
                      'decisions': sum(r['steps'] for r in rows),
                      'api_equivalent_usd': round(sum(r['cost_usd'] for r in rows), 6),
                      'file': str(out / f'{ARM}.jsonl')}), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('stage', choices=[SPLIT, 'export'])
    parser.add_argument('--arm', choices=ARMS, help='the arm to run (required to run games)')
    parser.add_argument('--workers', type=int, default=4)
    parser.add_argument('--limit', type=int, help='only the first N games in the frozen manifest order (a smoke test)')
    parser.add_argument('--out', type=Path, default=OUT, help='where traces and rows go (default: $ALFWORLD_OUT, else <arm folder>/out)')
    parser.add_argument('--shim-url', default='http://127.0.0.1:18973')
    parser.add_argument('--shim-log', type=Path, help="the shim's --log file (required to run games)")
    parser.add_argument('--resume-infrastructure', action='store_true',
                        help='resume attempts stopped by a shim refusal (429/503) or a transport error by exact '
                             'replay, without redoing completed model decisions')
    args = parser.parse_args()
    manifest = validate()
    out = args.out.resolve()
    (out / 'traces').mkdir(parents=True, exist_ok=True)
    if args.stage == 'export':
        return export(manifest, out)
    image = container_ready()
    if CHECKED is not None:
        checked = json.loads((CHECKED / 'run-config.json').read_text())['invocations'][0]['image_id']
        assert (CHECKED / 'preflight.json').exists() and image == checked, f'{IMAGE} is not the image {CHECKED} checked'
    if args.arm is None or args.shim_log is None:
        parser.error('--arm and --shim-log are required to run games (costs are read from the shim log)')
    for name in ('STOP', 'TRIPPED'):
        assert not (args.shim_log.parent / name).exists(), f'{name} is beside the shim log: the shim refuses calls'
    try:
        urllib.request.urlopen(args.shim_url + '/', timeout=5)
    except urllib.error.HTTPError:
        pass   # the shim answers GET with 404: it is up
    settings = settings_of(manifest)
    advised = advised_games()
    tasks = list(manifest['splits'][SPLIT])
    assert len(tasks) == 134 and all(advised[t['task_id']] == t['family'] for t in tasks if t['task_id'] in advised)
    if args.arm == 'openviking-learned':
        assert (OUT / 'advice' / 'openviking-learned' / 'routes.json').exists(), 'render the experiences first'
    tasks = tasks[:args.limit] if args.limit else tasks
    config_path = out / 'run-config.json'
    config = json.loads(config_path.read_text()) if config_path.exists() else {'settings': settings, 'invocations': []}
    assert config['settings'] == settings, 'Settings changed since this run began'
    invocation = {'started_at': time.time(), 'arm': args.arm, 'workers': args.workers, 'games': len(tasks),
                  'limit': args.limit,
                  'resume_infrastructure': args.resume_infrastructure, 'image': IMAGE, 'image_id': image,
                  'container': CONTAINER, 'shim_url': args.shim_url, 'shim_log': str(args.shim_log.resolve()),
                  'harness_sha256': {p.name: sha(p) for p in sorted(HARNESS.glob('*.py'))}}
    config['invocations'].append(invocation)
    save(config_path, config)
    shim_log = ShimLog(args.shim_log)
    try:
        bounded_run(tasks, lambda task: one(task, args.arm, settings, out, args.shim_url, shim_log,
                                            args.resume_infrastructure), args.workers)
    finally:
        invocation['ended_at'] = time.time()
        save(config_path, config)
        export(manifest, out)


if __name__ == '__main__':
    main()
