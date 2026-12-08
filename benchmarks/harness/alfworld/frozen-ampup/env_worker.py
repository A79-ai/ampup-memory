"""Training-only ALFWorld subprocess. JSON protocol on stdout, diagnostics on stderr."""
import contextlib
import json
import sys
import traceback
from pathlib import Path

with contextlib.redirect_stdout(sys.stderr):
    import textworld
    from alfworld.agents.environment.alfred_tw_env import AlfredDemangler

env = None
for line in sys.stdin:
    try:
        request = json.loads(line)
        with contextlib.redirect_stdout(sys.stderr):
            if request['op'] == 'load':
                path = Path(request['path']).resolve()
                if not path.is_relative_to(Path('/work/data/json_2.1.1/train')):
                    raise ValueError('Only the official training split is permitted')
                if env:
                    env.close()
                env = textworld.start(str(path), textworld.EnvInfos(won=True), wrappers=[AlfredDemangler])
                state = env.reset()
                result = {'observation': state.feedback, 'won': bool(state.won), 'done': False}
            elif request['op'] == 'step':
                state, score, done = env.step(request['action'])
                result = {'observation': state.feedback, 'won': bool(state.won), 'done': bool(done)}
            elif request['op'] == 'close':
                if env:
                    env.close()
                result = {'closed': True}
            else:
                raise ValueError('Unknown operation')
        print(json.dumps(result), flush=True)
    except Exception as exc:
        traceback.print_exc(file=sys.stderr)
        print(json.dumps({'error': f'{type(exc).__name__}: {exc}'}), flush=True)

