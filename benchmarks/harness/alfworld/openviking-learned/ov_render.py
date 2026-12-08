#!/usr/bin/env python3
"""The `openviking-learned` arm's memory for each game: OpenViking's own experiences, as its own retrieval ranks them.

    OPENROUTER_API_KEY=... ~/.venvs/evals/bin/python ov_render.py export --ws <trained workspace>
    OPENROUTER_API_KEY=... ~/.venvs/evals/bin/python ov_render.py render --ws <trained workspace> [--port 9756]

`export` copies the experiences OpenViking 0.4.23's trainer wrote for the user `alfworld-train`
(<ws>/viking/default/user/alfworld-train/memories/experiences) to ../learn/experiences, without OpenViking's metadata
block (evals/builds/openviking_learned.strip_fields).

`render` starts openviking-server on the trained workspace and, for each of the 134 valid_unseen games, asks `find`
over that user's experiences with the question the frozen memstore arm routed the game on ("Current goal: <task>" and
the game's initial observation, from the frozen run's no-memory traces, which the preflight checked are the
environment's own), then keeps the top experiences by OpenViking's score, each whole, while the text stays within the
frozen protocol's 3,500-character memory budget (when the best one alone is longer, it is served cut to the budget at
a line, with the marker memstore's cut notes carry, as the frozen run served memstore's) (evals/builds/openviking_learned.ranked and compose, as the ORCA-bench
and SWE-ContextBench arms). Each game's text goes to ../advice/openviking-learned/<task_id, / as __>.txt; a game for which no
experience fits gets no file, so nothing is served; ../advice/openviking-learned/routes.json says what each game got.
"""
import argparse
import hashlib
import json
import os
import sys
import tarfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent   # harness/alfworld
SHARED = REPO / 'shared'
OUT = Path(os.environ.get('ALFWORLD_OUT', HERE / 'out')).resolve()
sys.path.insert(0, str(REPO.parent / 'common'))   # harness/common: the shared evals package

from evals.builds import openviking  # noqa: E402
from evals.builds.openviking_learned import POOL, compose, openviking_find, ranked, strip_fields  # noqa: E402

USER = 'alfworld-train'
LIMIT = 3500   # the frozen manifest's memory_max_characters
# memstore's notes were cut to the same budget this way (the frozen run's served advice; teacher-only cold_advice.cut)
CUT = '[…] (cut to fit: get_advice returns the whole answer)\n'


def cut(text):
    if len(text) <= LIMIT:
        return text
    kept = ''
    for line in text.splitlines(keepends=True):
        if len(kept) + len(line) + len(CUT) > LIMIT:
            break
        kept += line
    return kept + CUT
FROZEN = Path(os.environ.get('ALFWORLD_FROZEN_DIR', REPO / 'offline' / 'out' / 'results' / 'alfworld' / '2026-10-31-frozen')).resolve()   # offline/alfworld_artifact.py output


def export(ws):
    src = Path(ws) / 'viking' / 'default' / 'user' / USER / 'memories' / 'experiences'
    dest = OUT / 'learn' / 'experiences'
    dest.mkdir(parents=True, exist_ok=True)
    names = sorted(p.name for p in src.glob('*.md') if not p.name.startswith('.'))
    for n in names:
        (dest / n).write_text(strip_fields((src / n).read_text()))
    print(json.dumps({'experiences': len(names), 'to': str(dest)}))


def games():
    """task_id -> the question the frozen memstore arm routed on, for the 134 valid_unseen games in manifest order."""
    manifest = json.loads((SHARED / 'frozen-splits.json').read_text())
    with tarfile.open(FROZEN / 'traces.tar.gz') as tar:
        traces = [json.load(tar.extractfile(m)) for m in tar.getmembers() if m.isfile() and m.name.endswith('.json')]
    base = {t['task_id']: t for t in traces if t.get('arm', 'baseline') == 'baseline' and t.get('split') == 'valid_unseen'}
    out = {}
    for g in manifest['splits']['valid_unseen']:
        t = base[g['task_id']]
        task = t['initial_observation'].split('Your task is to:')[-1].strip()
        out[g['task_id']] = 'Current goal: ' + task + '\n\nInitial observation:\n' + t['initial_observation']
    assert len(out) == 134
    return out


def render(ws, port):
    exp = OUT / 'learn' / 'experiences'
    texts = {p.name: p.read_text() for p in sorted(exp.glob('*.md'))}
    dest = OUT / 'advice' / 'openviking-learned'
    dest.mkdir(parents=True, exist_ok=True)
    spec = {'openviking': {'embedding': {'model': 'openai/text-embedding-3-small', 'api_base': openviking.OPENROUTER,
                                         'dimension': 1536}}}
    srv = openviking.Server(spec, ws, port)
    routes = {}
    try:
        find = openviking_find(srv.url)
        for task_id, q in games().items():
            hits = ranked(find, USER, q, texts)
            text, kept = compose(hits, texts, LIMIT)
            if not kept and hits:   # the best experience alone is over the budget: it, cut as memstore's notes were
                name, score = hits[0]
                text = cut(f"# Experience: {name[:-3]}\n\n{texts[name].strip()}\n")
                kept = [[name, round(score, 4), len(text), 'cut']]
            if kept:
                (dest / (task_id.replace('/', '__') + '.txt')).write_text(text)
            routes[task_id] = {'query_sha256': hashlib.sha256(q.encode()).hexdigest(), 'candidates': len(hits),
                               'kept': kept, 'chars': len(text) if kept else 0}
    finally:
        srv.close()
    n = [len(r['kept']) for r in routes.values()]
    summary = {'budget': LIMIT, 'budget_from': "the frozen manifest's memory_max_characters", 'pool': POOL,
               'experiences': len(texts), 'games': len(routes),
               'experiences_served': {'min': min(n), 'max': max(n), 'mean': round(sum(n) / len(n), 2)},
               'no_memory': sum(1 for x in n if not x)}
    (dest / 'routes.json').write_text(json.dumps({**summary, 'games_served': routes}, indent=1, sort_keys=True) + '\n')
    print(json.dumps(summary))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('stage', choices=['export', 'render'])
    ap.add_argument('--ws', required=True)
    ap.add_argument('--port', type=int, default=9756)
    a = ap.parse_args()
    if a.stage == 'export':
        export(a.ws)
    else:
        if not os.environ.get('OPENROUTER_API_KEY'):
            raise SystemExit('set OPENROUTER_API_KEY: OpenViking embeds each query through OpenRouter')
        render(a.ws, a.port)


if __name__ == '__main__':
    main()
