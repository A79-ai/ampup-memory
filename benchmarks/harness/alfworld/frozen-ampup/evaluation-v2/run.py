"""Paired frozen-memory experiment. All paid calls use the original cumulative ledger."""
import argparse
from collections import Counter
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request

OUT = Path(__file__).resolve().parent
ROOT = OUT.parent
sys.path.insert(0, str(ROOT))
from learn import BIN, environment
# Optional: the engine source file prepare.py pinned (AMPUP_MEMORY_ADVICE_SRC); unpinned when prepare.py ran without it.
ADVICE_SRC = os.environ.get('AMPUP_MEMORY_ADVICE_SRC')
from train import CONTAINER
from dispatch import bounded_run

MEMORY_PREFIX = 'Relevant memories from earlier training attempts follow. They may contain mistakes; follow the current goal and environment feedback.\n\n'


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def save(path, data):
    temp = path.with_suffix('.tmp')
    temp.write_text(json.dumps(data, indent=2) + '\n')
    temp.replace(path)


def post(port, path, body, tag=None):
    headers = {'Content-Type': 'application/json'}
    if tag:
        headers['X-Run-Tag'] = tag
    request = urllib.request.Request(f'http://127.0.0.1:{port}' + path,
        data=json.dumps(body).encode(), headers=headers)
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


class BM25:
    def __init__(self):
        self.rows = [json.loads(line) for line in (ROOT / 'training-runs.jsonl').read_text().splitlines()]
        self.docs = [f"Training goal: {r['task']}\nOfficial outcome: {r['outcome']} (reward {r['reward']:+d})\nObserved training trace:\n{r['trace']}" for r in self.rows]
        self.tf = [Counter(self.tokens(d)) for d in self.docs]
        self.lengths = [sum(c.values()) for c in self.tf]
        self.avg = sum(self.lengths) / len(self.lengths)
        df = Counter(token for counts in self.tf for token in counts)
        self.idf = {t: math.log(1 + (len(self.rows) - n + 0.5) / (n + 0.5)) for t, n in df.items()}

    @staticmethod
    def tokens(text):
        return re.findall(r'[a-z0-9]+', text.lower())

    def get(self, query, cap):
        query = set(self.tokens(query))
        scores = []
        for i, tf in enumerate(self.tf):
            score = sum(self.idf.get(t, 0) * (tf[t] * 2.5) /
                        (tf[t] + 1.5 * (0.25 + 0.75 * self.lengths[i] / self.avg))
                        for t in query if tf[t])
            scores.append((score, i))
        chosen, seen, pieces = [], set(), []
        for score, i in sorted(scores, key=lambda pair: (-pair[0], self.rows[pair[1]]['id'])):
            row = self.rows[i]
            if score <= 0 or row['task'] in seen:
                continue
            seen.add(row['task'])
            chosen.append({'id': row['id'], 'score': score, 'task': row['task']})
            pieces.append(self.docs[i])
            if len(chosen) == 2:
                break
        text = '\n\n---\n\n'.join(pieces)
        if len(text) > cap:
            text = text[:cap - 24] + '\n[training excerpt cut]'
        return {'advice': text, 'selected': chosen}


def one(task, arm, manifest, bm25, recover=False):
    tag = hashlib.sha256((task['split'] + ':' + task['task_id'] + ':' + arm + ':0').encode()).hexdigest()[:16]
    path = OUT / 'traces' / f'{tag}.json'
    existing = None
    if path.exists():
        existing = json.loads(path.read_text())
        if existing['status'] in ('success', 'failure'):
            return existing
        if not (recover and existing['status'] == 'infrastructure_error' and
                existing.get('error', '').startswith('HTTPError: HTTP Error 502')):
            raise RuntimeError('Unresolved attempt exists; no silent retry: ' + tag)
        (OUT / 'infrastructure-pauses').mkdir(exist_ok=True)
        shutil.copyfile(path, OUT / 'infrastructure-pauses' / f'{tag}.{time.time_ns()}.json')
    record = existing or {'id': tag, 'task_id': task['task_id'], 'split': task['split'], 'family': task['family'],
              'arm': arm, 'repeat': 0, 'status': 'running', 'steps': [], 'usage_cost_usd': 0,
              'started_at': time.time()}
    if existing is not None:
        record.setdefault('recoveries', []).append({'resumed_at': time.time(),
            'previous_ended_at': record.pop('ended_at'), 'previous_error': record.pop('error'),
            'completed_decisions': len(record['steps']), 'method': 'exact observation-checked replay; reuse advice and prior model replies'})
        record['status'] = 'running'
    env = None
    try:
        env = Env(OUT / 'traces' / f'{tag}.environment.log')
        state = env.ask({'op': 'load', 'path': '/work/' + task['path']})
        assert not state['won']
        if existing is not None:
            assert record['initial_observation'] == state['observation'], 'Recovery initial observation changed'
        record['initial_observation'] = state['observation']
        record['task'] = state['observation'].split('Your task is to:')[-1].strip()
        query = 'Current goal: ' + record['task'] + '\n\nInitial observation:\n' + state['observation']
        record['retrieval_query'] = query
        start = time.time()
        if existing is not None:
            retrieved = record['retrieval']
        elif arm == 'memstore':
            retrieved = post(18974, '/advice', {'question': query,
                'max_chars': manifest['memory_max_characters'], 'format': 'notes'})
        elif arm == 'raw_history':
            retrieved = bm25.get(query, manifest['memory_max_characters'])
        else:
            retrieved = {'advice': None}
        if existing is None:
            record['retrieval_seconds'] = time.time() - start
        record['retrieval'] = retrieved
        memory = retrieved.get('advice') or ''
        assert len(memory) <= manifest['memory_max_characters']
        prompt = (OUT / 'agent-prompt.txt').read_text()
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
        for step in range(len(record['steps']), manifest['max_decisions']):
            start = time.time()
            answer = post(18973, '/v1/chat/completions', {'model': manifest['model'], 'messages': messages,
                'max_tokens': manifest['max_output_tokens'], 'reasoning': {'effort': manifest['reasoning_effort']}},
                f"eval/{task['split']}/{arm}/{tag}/step-{step + 1}")
            record['usage_cost_usd'] += answer['usage']['cost']
            choice = answer['choices'][0]
            content = choice['message'].get('content') or ''
            match = re.search(r'^Action:\s*(.+?)\s*$', content, re.M | re.I)
            action = match.group(1).strip().strip('`') if match else None
            stepdata = {'step': step + 1, 'reply': content, 'action': action, 'usage': answer['usage'],
                        'generation_id': answer.get('id'), 'model_seconds': time.time() - start}
            messages.append({'role': 'assistant', 'content': content})
            if not action or choice.get('finish_reason') == 'length':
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
        record['status'] = 'budget_stopped' if isinstance(exc, urllib.error.HTTPError) and exc.code == 402 else 'infrastructure_error'
        record['error'] = f'{type(exc).__name__}: {exc}'[:500]
    finally:
        if env:
            env.close()
        record['ended_at'] = time.time()
        save(path, record)
    print(json.dumps({k: record[k] for k in ('id', 'split', 'arm', 'family', 'status')} |
                     {'steps': len(record['steps']), 'actor_cost_usd': record['usage_cost_usd']}), flush=True)
    return record


def validate(manifest):
    for relative, digest in manifest['inputs'].items():
        assert sha(ROOT / relative) == digest, relative
    for name, digest in manifest['harness_sha256'].items():
        assert sha(OUT / name) == digest, name
    assert sha(BIN) == manifest['binary_sha256'], 'MEMSTORE_BIN is not the binary prepare.py pinned'
    if manifest['advice_source_sha256'] is not None:
        assert ADVICE_SRC and sha(Path(ADVICE_SRC)) == manifest['advice_source_sha256']
    for tasks in manifest['splits'].values():
        for task in tasks:
            assert sha(ROOT / task['path']) == task['sha256']
    frozen = json.loads((ROOT / 'store-checksums.json').read_text())
    assert all(sha(ROOT / 'store' / p) == h for p, h in frozen.items())


def wait_gateway(proc):
    for _ in range(120):
        if proc.poll() is not None:
            raise RuntimeError('Gateway exited; inspect redacted log')
        try:
            with urllib.request.urlopen('http://127.0.0.1:18973/status', timeout=1) as r:
                status = json.load(r)
            assert not status['halted']
            return
        except (urllib.error.URLError, TimeoutError):
            time.sleep(0.5)
    raise RuntimeError('Gateway failed to become ready')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('stage', choices=['preflight', 'valid_seen', 'valid_unseen'])
    parser.add_argument('--workers', type=int, default=16)
    parser.add_argument('--resume-infrastructure', action='store_true', help='Explicitly recover reviewed HTTP 502 interruptions by exact replay, without redoing completed model decisions')
    args = parser.parse_args()
    manifest = json.loads((OUT / 'manifest.json').read_text())
    validate(manifest)
    (OUT / 'traces').mkdir(exist_ok=True)
    gateway = server = None
    prices = ROOT / 'model-prices.json'
    original_prices = prices.read_bytes()
    before = json.loads((ROOT / 'budget-ledger.json').read_text())
    before_ids = {c['id'] for c in before['calls']}
    docker_was_running = subprocess.check_output(['docker', 'inspect', '-f', '{{.State.Running}}', CONTAINER], text=True).strip() == 'true'
    if not docker_was_running:
        subprocess.run(['docker', 'start', CONTAINER], check=True, stdout=subprocess.DEVNULL)
    try:
        if args.stage == 'preflight':
            env = Env(OUT / 'preflight.environment.log')
            checks = []
            try:
                for tasks in manifest['splits'].values():
                    for task in tasks:
                        state = env.ask({'op': 'load', 'path': '/work/' + task['path']})
                        assert 'Your task is to:' in state['observation'] and not state['won']
                        checks.append({'task_id': task['task_id'], 'split': task['split'], 'load_ok': True})
            finally:
                env.close()
            save(OUT / 'preflight.json', {'checks': checks, 'paid_calls': 0, 'oracle_information_returned': False})
            print(json.dumps({'environment_preflight_passed': len(checks)}), flush=True)
            return
        assert (OUT / 'preflight.json').exists()
        if args.stage == 'valid_unseen':
            seen = [json.loads(p.read_text()) for p in (OUT / 'traces').glob('*.json')]
            seen = [r for r in seen if r['split'] == 'valid_seen']
            assert len(seen) == 90 and all(r['status'] in ('success', 'failure') for r in seen)
        with (OUT / f'{args.stage}.gateway.log').open('a') as glog, (OUT / f'{args.stage}.server.log').open('a') as slog:
            gateway = subprocess.Popen([sys.executable, str(ROOT / 'budget_gateway.py')] + (['--key-file', os.environ['OPENROUTER_KEY_FILE']] if os.environ.get('OPENROUTER_KEY_FILE') else []), stdout=glog, stderr=glog)
            wait_gateway(gateway)
            env = environment(root=OUT)
            env.update({'MEMSTORE_MAINTAIN_SECS': '0', 'MEMSTORE_METRICS_PORT': '18975'})
            save(OUT / 'serving-config.json', {k: v for k, v in env.items() if k.startswith('MEMSTORE_')})
            server = subprocess.Popen([str(BIN), '--direct', 'serve', 'org', '18974', '--local', str(OUT / 'store')],
                                      env=env, stdout=slog, stderr=slog)
            for _ in range(120):
                if server.poll() is not None:
                    raise RuntimeError('Memstore server exited; inspect local log')
                try:
                    keys = post(18974, '/document', {'calls': [['advice/']]})['replies'][0]
                    break
                except (urllib.error.URLError, ConnectionError):
                    time.sleep(0.5)
            else:
                raise RuntimeError('Memstore failed to become ready')
            original_docs = json.loads((ROOT / 'learned-documents.json').read_text())
            assert set(keys) == set(original_docs)
            for key in keys:
                actual = post(18974, '/document', {'calls': [[key, None, 100000]]})['replies'][0]
                assert actual['text'] == original_docs[key]['text']
            bm25 = BM25()
            jobs = []
            for i, task in enumerate(manifest['splits'][args.stage]):
                arms = manifest['arms']
                # Balance service/time effects across arms instead of running one arm first.
                jobs.extend((task, arm) for arm in arms[i % 3:] + arms[:i % 3])
            bounded_run(jobs, lambda job: one(job[0], job[1], manifest, bm25, args.resume_infrastructure), args.workers)
            for key in keys:
                actual = post(18974, '/document', {'calls': [[key, None, 100000]]})['replies'][0]
                assert actual['text'] == original_docs[key]['text']
    finally:
        for proc in (server, gateway):
            if proc is not None:
                proc.terminate()
                try:
                    proc.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
        if not docker_was_running:
            subprocess.run(['docker', 'stop', CONTAINER], check=True, stdout=subprocess.DEVNULL)
        if prices.exists() and gateway is not None:
            (OUT / f'{args.stage}.model-prices.json').write_bytes(prices.read_bytes())
        prices.write_bytes(original_prices)
        after = json.loads((ROOT / 'budget-ledger.json').read_text())
        cost_path = OUT / f'{args.stage}.cost.json'
        previous_cost = json.loads(cost_path.read_text()) if cost_path.exists() else {}
        stage_ids = set(previous_cost.get('call_ids', [])) | {c['id'] for c in after['calls'] if c['id'] not in before_ids}
        calls = [c for c in after['calls'] if c['id'] in stage_ids]
        save(OUT / f'{args.stage}.cost.json', {
            'calls': len(calls), 'call_ids': [c['id'] for c in calls],
            'confirmed_usd': sum(c.get('charged_usd', 0) for c in calls),
            'accounted_usd': sum(c.get('charged_usd', c['reserved_usd']) for c in calls),
            'cumulative_accounted_usd': sum(c.get('charged_usd', c['reserved_usd']) for c in after['calls']),
            'pending_calls': sum(c['status'] == 'pending' for c in after['calls']),
            'invocations': previous_cost.get('invocations', []) + [{'workers': args.workers, 'resume_infrastructure': args.resume_infrastructure, 'harness_sha256': sha(Path(__file__))}]})
        validate(manifest)


if __name__ == '__main__':
    main()
