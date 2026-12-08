"""Import scored ALFWorld training runs and learn advice through the shared budget gateway."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import urllib.request

ROOT = Path(__file__).resolve().parent
# The memory engine. The published run used a private engine build (see README); MEMSTORE_BIN points this at the
# public `ampup-memory` binary, found on PATH by default.
BIN = Path(os.environ.get('MEMSTORE_BIN') or shutil.which('ampup-memory') or 'ampup-memory')
SCOPE = 'org'


def environment(port=18973, root=ROOT):
    # An allowlist keeps cloud credentials and the user's production memstore context out.
    env = {k: os.environ[k] for k in ('PATH', 'HOME', 'TMPDIR', 'LANG', 'LC_ALL', 'SSL_CERT_FILE')
           if k in os.environ}
    env.update({
        'OPENROUTER_API_KEY': 'local-budget-gateway',
        'MEMSTORE_ADVICE': 'openrouter',
        'MEMSTORE_ADVICE_URL': f'http://127.0.0.1:{port}/v1',
        'MEMSTORE_ADVICE_MODEL': 'anthropic/claude-opus-5.5',
        'MEMSTORE_ADVICE_ROUTE': 'openrouter',
        'MEMSTORE_ADVICE_ROUTE_URL': f'http://127.0.0.1:{port}/v1',
        'MEMSTORE_ADVICE_ROUTE_MODEL': 'anthropic/claude-haiku-5.5',
        'MEMSTORE_EXTRACT': 'off', 'MEMSTORE_COMPILE': 'off', 'MEMSTORE_JUDGE': 'off',
        'MEMSTORE_ADVICE_LEARN': 'off', 'MEMSTORE_ADVICE_JUDGE': 'off',
        'MEMSTORE_ADVICE_EVIDENCE': '0', 'MEMSTORE_ADVICE_HOLDOUT': '0',
        'MEMSTORE_ADVICE_TRIAL': '0', 'MEMSTORE_EMBED': 'local',
        'MEMSTORE_MODEL_CACHE': str(root / 'model-cache'),
        'MEMSTORE_RUNS_PER_DAY': '1000', 'MEMSTORE_LOG_PER_DAY': '5000',
    })
    return env


def command(args, env, name):
    with (ROOT / f'{name}.stdout.log').open('w') as out, (ROOT / f'{name}.stderr.log').open('w') as err:
        result = subprocess.run([str(BIN), '--direct', *args], env=env, stdout=out, stderr=err)
    if result.returncode:
        raise RuntimeError(f'{name} failed; inspect its local logs before retrying')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--port', type=int, default=18973)
    args = parser.parse_args()
    runs = ROOT / 'training-runs.jsonl'
    if not runs.exists() or not runs.read_text().strip():
        raise RuntimeError('No scored training runs to learn from')
    rows = [json.loads(line) for line in runs.read_text().splitlines()]
    if any(r['reward'] not in (-1, 1) or r['outcome'] not in ('success', 'failure') for r in rows):
        raise RuntimeError('Only completed attempts with official outcomes may enter training')
    status = json.load(urllib.request.urlopen(f'http://127.0.0.1:{args.port}/status', timeout=10))
    if status['halted']:
        raise RuntimeError('Budget gateway halted; review accounting before learning')
    digest = hashlib.sha256(runs.read_bytes()).hexdigest()
    receipt = ROOT / 'import-receipt.json'
    if receipt.exists() and json.loads(receipt.read_text())['runs_sha256'] != digest:
        raise RuntimeError('Training data changed after import; do not mix memory builds')
    env = environment(args.port)
    public_config = {k: v for k, v in env.items() if k.startswith('MEMSTORE_')}
    (ROOT / 'learning-config.json').write_text(json.dumps(public_config, indent=2))
    store = str(ROOT / 'store')
    if not receipt.exists():
        command(['runs', 'load', SCOPE, str(runs), '--local', store], env, 'import')
        receipt.write_text(json.dumps({'runs_sha256': digest, 'records': len(rows)}, indent=2))
    command(['advice', SCOPE, '--local', store, '--min-wrong', '2'], env, 'learning')
    result = json.loads((ROOT / 'learning.stdout.log').read_text())
    (ROOT / 'learning-summary.json').write_text(json.dumps(result, indent=2))
    command(['qa-log', SCOPE, '--local', store], env, 'qa-verification')
    print(json.dumps({'records': len(rows), 'learning': result,
                     'budget': json.load(urllib.request.urlopen(f'http://127.0.0.1:{args.port}/status', timeout=10))}))


if __name__ == '__main__':
    main()
