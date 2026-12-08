"""Held-out worker: only exact frozen manifest assets, only public feedback and reward."""
import contextlib
import hashlib
import json
from pathlib import Path
import sys
import traceback

with contextlib.redirect_stdout(sys.stderr):
    import textworld
    from alfworld.agents.environment.alfred_tw_env import AlfredDemangler

manifest = json.loads(Path('/work/evaluation-v2/manifest.json').read_text())
allowed = {str((Path('/work') / t['path']).resolve()): t['sha256']
           for tasks in manifest['splits'].values() for t in tasks}
env = None
for line in sys.stdin:
    try:
        req = json.loads(line)
        with contextlib.redirect_stdout(sys.stderr):
            if req['op'] == 'load':
                path = Path(req['path']).resolve()
                if str(path) not in allowed or hashlib.sha256(path.read_bytes()).hexdigest() != allowed[str(path)]:
                    raise ValueError('Asset not in frozen evaluation manifest, or checksum differs')
                if env:
                    env.close()
                env = textworld.start(str(path), textworld.EnvInfos(won=True), wrappers=[AlfredDemangler])
                state = env.reset()
                result = {'observation': state.feedback, 'won': bool(state.won), 'done': False}
            elif req['op'] == 'step':
                state, score, done = env.step(req['action'])
                result = {'observation': state.feedback, 'won': bool(state.won), 'done': bool(done)}
            else:
                raise ValueError('Unknown operation')
        print(json.dumps(result), flush=True)
    except Exception as exc:
        traceback.print_exc(file=sys.stderr)
        print(json.dumps({'error': f'{type(exc).__name__}: {exc}'}), flush=True)
if env:
    env.close()
