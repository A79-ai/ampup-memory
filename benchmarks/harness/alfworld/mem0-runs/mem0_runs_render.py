#!/usr/bin/env python3
"""The `mem0-runs` arm's memory for each game: the training attempts mem0's search ranks first.

    python3 mem0_runs_render.py --build <mem0 build dir> [--out <dir>]

A copy of ../../2026-11-04-openviking-runs/harness/ov_runs_render.py with mem0 in OpenViking's place as the ranker;
everything else is that script's. The Mem0 Platform holds the same 120 graded training attempts memstore learned from
as one collection, alfworld-runs, spread over six user ids bench-mem0-alfworld-runs-s00..s05 of 20 attempts each (the
Platform fills one user id at a time; evals/mem0_platform.py): each attempt written up by Claude
Opus 5.5 as an episode, from which mem0 extracted memories with its own model, each memory carrying the attempt it came
from (metadata.doc, alfworld-runs/<run id>). For each of the 134 valid_unseen games, a search with the question the
frozen memstore arm routed on ("Current goal: <task>" and the initial observation, from the frozen run's no-memory
traces) returns mem0's best POOL memories; the attempts they came from, each at its best memory's score
(evals/mem0_platform.py hits), are the ranking. What is served is each attempt's own document, OpenViking's run_text
(the build's docs.jsonl.gz), not mem0's memories or the Opus episode: the best attempts, each whole, while the text stays
within the frozen protocol's 3,500-character memory budget, and the best one cut at a line with the marker memstore's
cut notes carry when it alone is longer. Each game's text goes to <out>/advice/mem0-runs/<task_id, / as __>.txt, and
routes.json says what each game got, the ranking it came from, and which build (docs and memories sha256) ranked it.

The Platform has no snapshots, so before it searches this checks that the collection still holds exactly the memories
the build exported (memories.jsonl.gz, pinned by summary.json).
"""
import argparse
import collections
import gzip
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

from evals import mem0_platform as M  # noqa: E402

COLLECTION = 'alfworld-runs'
ARM = 'mem0-runs'
LIMIT = 3500   # the frozen manifest's memory_max_characters
CUT = '[…] (cut to fit: get_advice returns the whole answer)\n'
FROZEN = Path(os.environ.get('ALFWORLD_FROZEN_DIR', REPO / 'offline' / 'out' / 'results' / 'alfworld' / '2026-10-31-frozen')).resolve()   # offline/alfworld_artifact.py output
POOL = M.POOL   # memories asked for per search, as the other mem0 arms (30); at most 3 attempts fit the budget


def sha(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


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


def pack(ranked, docs):
    """ov_runs_render's packing, unchanged: whole attempts in rank order while the joined text fits LIMIT, stopping at
    the first that doesn't; the best one cut when even it doesn't fit. (text, kept)."""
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
    return text, kept


def mem0_search(mem, uids, pool=POOL):
    """The ranker: mem0's best `pool` memories for the question over the collection's user ids, as [(doc, best score,
    memories of it in the pool)], every distinct attempt they name, best first."""
    def search(q):
        memories = mem.search(q, uids, pool)
        n = collections.Counter((m.get('metadata') or {}).get('doc') for m in memories)
        return [(doc, score, n[doc]) for doc, score, _ in M.hits(memories, top_k=len(memories))]
    return search


def render(search, docs, dest, build=None, pool=POOL, uids=None):
    """Every game's memory from `search` (question -> [(doc, score, memories)]) over `docs` (mem0_platform.Docs), to
    dest/<task_id, / as __>.txt and dest/routes.json."""
    dest.mkdir(parents=True, exist_ok=True)
    routes = {}
    for task_id, q in games().items():
        ranked, texts, found = [], {}, []
        for doc, score, n in search(q):
            rid = doc.split('/', 1)[-1]
            found.append([rid, round(float(score), 4), n])
            text = docs.read(doc, [COLLECTION])
            if text is not None and rid not in texts:
                texts[rid] = text
                ranked.append((rid, float(score)))
        text, kept = pack(ranked, texts)
        if kept:
            (dest / (task_id.replace('/', '__') + '.txt')).write_text(text)
        routes[task_id] = {'query_sha256': hashlib.sha256(q.encode()).hexdigest(), 'candidates': len(ranked),
                           'kept': kept, 'chars': len(text) if kept else 0, 'ranked': found,
                           # every ranked attempt fit: the ranking ran out before the budget did
                           'ranking_exhausted': bool(kept) and len(kept) == len(ranked) and kept[-1][-1] != 'cut'}
    n = [len(r['kept']) for r in routes.values()]
    summary = {'budget': LIMIT, 'pool': pool, 'runs': sum(1 for d in docs.collection.values() if d == COLLECTION),
               'games': len(routes), 'runs_served': {'min': min(n), 'max': max(n), 'mean': round(sum(n) / len(n), 2)},
               'no_memory': sum(1 for x in n if not x),
               'ranking_exhausted': sum(r['ranking_exhausted'] for r in routes.values()),
               'ranker': f'mem0 Platform search over user ids {", ".join(uids or [])}, top_k {pool} memories, threshold '
                         f'{M.THRESHOLD}; attempts by best memory score (evals/mem0_platform.py hits)',
               'build': build}
    (dest / 'routes.json').write_text(json.dumps({**summary, 'games_served': routes}, indent=1, sort_keys=True) + '\n')
    print(json.dumps({k: v for k, v in summary.items() if k != 'build'}))
    return routes


def checked_build(build_dir, mem, uids):
    """The build's pins, after checking its files against summary.json and the Platform's memories (every user id of
    the collection) against the build's export."""
    summary = json.loads((build_dir / 'summary.json').read_text())
    assert sha(build_dir / 'docs.jsonl.gz') == summary['docs_sha256'], 'docs.jsonl.gz is not the build summarised'
    assert sha(build_dir / 'memories.jsonl.gz') == summary['memories_sha256'], 'memories.jsonl.gz changed since export'
    with gzip.open(build_dir / 'memories.jsonl.gz', 'rt') as f:
        exported = [r for r in map(json.loads, f) if r['collection'] == COLLECTION]
    assert exported and len(exported) == sum(summary['memories'][u] for u in uids)
    live = [m for u in uids for m in mem.memories(u)]
    key = lambda r: (r['id'], r.get('memory'), (r.get('metadata') or {}).get('doc'))  # noqa: E731
    assert sorted(map(key, live)) == sorted(map(key, exported)), \
        f'{COLLECTION} no longer holds the memories the build exported ({len(live)} vs {len(exported)})'
    return {'dir': build_dir.name, 'docs_sha256': summary['docs_sha256'],
            'memories_sha256': summary['memories_sha256'], 'memories': len(exported),
            'docs_without_memories': summary.get('docs_without_memories'), 'user_ids': uids,
            'episodes': summary.get('episodes'), 'exported_at': summary.get('exported_at')}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--build', type=Path, required=True,
                    help="evals/builds/mem0_ingest.py's --out: docs.jsonl.gz, memories.jsonl.gz, summary.json")
    ap.add_argument('--out', type=Path, default=OUT, help='the run folder whose advice/mem0-runs/ gets the memory')
    a = ap.parse_args()
    mem = M.Mem0()
    docs = M.Docs(str(a.build / 'docs.jsonl.gz'))
    uids = docs.uids([COLLECTION])
    build = checked_build(a.build.resolve(), mem, uids)
    render(mem0_search(mem, uids), docs, a.out / 'advice' / ARM, build, uids=uids)


if __name__ == '__main__':
    main()
