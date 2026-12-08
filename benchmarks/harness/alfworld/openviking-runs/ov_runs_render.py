#!/usr/bin/env python3
"""The `openviking-runs` arm's memory for each game: the training attempts OpenViking's own retrieval ranks first.

    OPENROUTER_API_KEY=... ~/.venvs/evals/bin/python ov_runs_render.py --ws <workspace> --docs <src/alfworld-runs> \
        [--port 9598]

The workspace holds the 120 graded training attempts memstore learned from as one collection,
viking://resources/alfworld-runs, one document per attempt (its goal, outcome, the grader's verdict and the condensed
trace), summarised by Claude Opus 5.5 (evals/builds/openviking_runs_ingest.py). For each of the 134 valid_unseen games,
`find` over that collection with the question the frozen memstore arm routed on ("Current goal: <task>" and the initial
observation, from the frozen run's no-memory traces) ranks the attempts; the best are kept, each whole, while the text
stays within the frozen protocol's 3,500-character memory budget, as its BM25 arm kept the most similar attempts. When
the best one alone is longer, it is served cut at a line with the marker memstore's cut notes carry.
Each game's text goes to ../advice/openviking-runs/<task_id, / as __>.txt, and routes.json says what each game got.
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

COLLECTION = 'viking://resources/alfworld-runs'
LIMIT = 3500   # the frozen manifest's memory_max_characters
CUT = '[…] (cut to fit: get_advice returns the whole answer)\n'
FROZEN = Path(os.environ.get('ALFWORLD_FROZEN_DIR', REPO / 'offline' / 'out' / 'results' / 'alfworld' / '2026-10-31-frozen')).resolve()   # offline/alfworld_artifact.py output
POOL = 20


def cut(text):
    if len(text) <= LIMIT:
        return text
    kept = ''
    for line in text.splitlines(keepends=True):
        if len(kept) + len(line) + len(CUT) > LIMIT:
            break
        kept += line
    return kept + CUT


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


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--ws', required=True)
    ap.add_argument('--docs', required=True, help='the ingested documents, one <run id>.md each')
    ap.add_argument('--port', type=int, default=9598)
    a = ap.parse_args()
    docs = {p.stem: p.read_text() for p in Path(a.docs).glob('*.md')}
    dest = OUT / 'advice' / 'openviking-runs'
    dest.mkdir(parents=True, exist_ok=True)
    spec = {'openviking': {'embedding': {'model': 'openai/text-embedding-3-small', 'api_base': openviking.OPENROUTER,
                                         'dimension': 1536}}}
    srv = openviking.Server(spec, a.ws, a.port)
    routes = {}
    try:
        for task_id, q in games().items():
            ranked = []
            for h in srv.find(q, COLLECTION, POOL):
                rid = str(h.get('uri', '')).rstrip('/').rsplit('/', 1)[-1]
                rid = rid[:-3] if rid.endswith('.md') else rid
                if rid in docs and rid not in [r for r, _ in ranked]:
                    ranked.append((rid, float(h.get('score') or 0)))
            blocks, kept = [], []
            for rid, score in ranked:
                block = docs[rid].strip() + '\n'
                if len('\n'.join(blocks + [block])) > LIMIT:
                    break
                blocks.append(block)
                kept.append([rid, round(score, 4), len(block)])
            text = '\n'.join(blocks)
            if not kept and ranked:
                rid, score = ranked[0]
                text = cut(docs[rid].strip() + '\n')
                kept = [[rid, round(score, 4), len(text), 'cut']]
            if kept:
                (dest / (task_id.replace('/', '__') + '.txt')).write_text(text)
            routes[task_id] = {'query_sha256': hashlib.sha256(q.encode()).hexdigest(), 'candidates': len(ranked),
                               'kept': kept, 'chars': len(text) if kept else 0}
    finally:
        srv.close()
    n = [len(r['kept']) for r in routes.values()]
    summary = {'budget': LIMIT, 'pool': POOL, 'runs': len(docs), 'games': len(routes),
               'runs_served': {'min': min(n), 'max': max(n), 'mean': round(sum(n) / len(n), 2)},
               'no_memory': sum(1 for x in n if not x)}
    (dest / 'routes.json').write_text(json.dumps({**summary, 'games_served': routes}, indent=1, sort_keys=True) + '\n')
    print(json.dumps(summary))


if __name__ == '__main__':
    main()
