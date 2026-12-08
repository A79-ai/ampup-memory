"""Freeze evaluation cohorts and inputs without looking at held-out trajectories."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import sys
import time
import zipfile

OUT = Path(__file__).resolve().parent
ROOT = OUT.parent
sys.path.insert(0, str(ROOT))
from train import FAMILIES
from learn import BIN
ADVICE_SRC = os.environ.get('AMPUP_MEMORY_ADVICE_SRC')   # optional engine source file to pin as well


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    target = OUT / 'manifest.json'
    if target.exists():
        raise RuntimeError('Manifest is already frozen; inspect or resume it, never overwrite it')
    archive = ROOT / 'data/json_2.1.3_tw-pddl.zip'
    expected = json.loads((ROOT / 'assets.json').read_text())[1]['sha256']
    assert digest(archive) == expected
    train = json.loads((ROOT / 'split-manifest.json').read_text())
    train_ids = {t['task_id'] for t in train['tasks']}
    train_groups = {t['group'] for t in train['tasks']}
    splits = {}
    with zipfile.ZipFile(archive) as z:
        for split, count in [('valid_seen', 140), ('valid_unseen', 134)]:
            pool = []
            for member in sorted(z.namelist()):
                if not member.startswith(f'json_2.1.1/{split}/') or not member.endswith('/game.tw-pddl'):
                    continue
                parts = Path(member).parts
                assert len(parts) == 5 and '..' not in parts
                raw = z.read(member)
                # Only eligibility metadata; no goal predicates or plans enter agent inputs.
                assert json.loads(raw)['solvable'] is True
                group, trial = parts[2:4]
                family = group.split('-')[0]
                assert family in FAMILIES
                pool.append({'split': split, 'task_id': group + '/' + trial,
                             'group': group, 'family': family, 'path': 'data/' + member,
                             'sha256': hashlib.sha256(raw).hexdigest()})
            assert len(pool) == count, (split, len(pool))
            if split == 'valid_seen':
                by_family = {}
                for family in FAMILIES:
                    candidates = sorted((t for t in pool if t['family'] == family and t['group'] not in train_groups),
                        key=lambda t: hashlib.sha256(('42:' + t['task_id']).encode()).hexdigest())
                    chosen, groups = [], set()
                    for task in candidates:
                        if task['group'] not in groups:
                            chosen.append(task)
                            groups.add(task['group'])
                        if len(chosen) == 5:
                            break
                    assert len(chosen) == 5
                    by_family[family] = chosen
                selected = [by_family[f][i] for i in range(5) for f in FAMILIES]
            else:
                selected = sorted(pool, key=lambda t: hashlib.sha256(('42:' + t['task_id']).encode()).hexdigest())
            for task in selected:
                assert task['task_id'] not in train_ids
                assert task['group'] not in train_groups
                destination = ROOT / task['path']
                destination.parent.mkdir(parents=True, exist_ok=True)
                raw = z.read(task['path'].removeprefix('data/'))
                if destination.exists():
                    assert destination.read_bytes() == raw
                else:
                    destination.write_bytes(raw)
            splits[split] = selected
    assert not ({t['task_id'] for t in splits['valid_seen']} & {t['task_id'] for t in splits['valid_unseen']})
    assert not ({t['group'] for t in splits['valid_seen']} & {t['group'] for t in splits['valid_unseen']})
    scenes = {split: {t['group'].rsplit('-', 1)[-1] for t in tasks} for split, tasks in splits.items()}
    training_scenes = {t['group'].rsplit('-', 1)[-1] for t in train['tasks']}
    assert not scenes['valid_unseen'] & (training_scenes | scenes['valid_seen'])
    frozen = json.loads((ROOT / 'store-checksums.json').read_text())
    assert all(digest(ROOT / 'store' / p) == h for p, h in frozen.items())
    shutil.copytree(ROOT / 'store', OUT / 'store')
    shutil.copyfile(ROOT / 'agent-prompt.txt', OUT / 'agent-prompt.txt')
    ledger = json.loads((ROOT / 'budget-ledger.json').read_text())
    manifest = {
        'variant': 'unique exact shortened route key; full applicability check retained',
        'frozen_at': time.time(), 'seed': 42, 'splits': splits,
        'source_group_counts': {split: len({t['group'] for t in tasks}) for split, tasks in splits.items()},
        'scene_ids': {split: sorted(ids) for split, ids in scenes.items()},
        'training_scene_ids': sorted(training_scenes),
        'arms': ['baseline', 'raw_history', 'memstore'], 'repetitions': 1,
        'max_decisions': 50, 'model': 'anthropic/claude-haiku-5.5', 'max_output_tokens': 4096,
        'reasoning_effort': 'medium', 'temperature': None,
        'memory_max_characters': 3500,
        'context_cap_note': '3500 Unicode characters replaces the proposed approximate 1000-token limit; no exact Anthropic tokenizer is available. Same cap in both memory arms.',
        'retrieval_query': 'visible goal plus initial observation; no family or asset metadata',
        'raw_history': {'method': 'BM25', 'k1': 1.5, 'b': 0.75, 'top_k': 2,
                        'deduplicate': 'exact training goal', 'corpus': '120 scored training summaries',
                        'tokenization': 'lowercase ASCII alphanumeric words'},
        'infra_retry_policy': 'No automatic retries. Stop new scheduling on an infrastructure error or budget stop; preserve all costs and partial traces for review.',
        'inputs': {str(p.relative_to(ROOT)): digest(p) for p in [ROOT / 'training-runs.jsonl', ROOT / 'learned-documents.json',
                  OUT / 'agent-prompt.txt', ROOT / 'store-checksums.json']},
        'binary_sha256': digest(BIN),
        'advice_source_sha256': digest(Path(ADVICE_SRC)) if ADVICE_SRC else None,
        'harness_sha256': {p.name: digest(p) for p in [OUT / name for name in ('prepare.py', 'run.py', 'env_worker.py', 'dispatch.py')]},
        'initial_accounted_usd': sum(c.get('charged_usd', c['reserved_usd']) for c in ledger['calls']),
        'initial_call_ids': [c['id'] for c in ledger['calls']],
        'authorized_total_usd': 25, 'inference_cap_usd': 23, 'fee_reserve_usd': 2,
    }
    target.write_text(json.dumps(manifest, indent=2) + '\n')
    print(json.dumps({'frozen_tasks': {s: len(ts) for s, ts in splits.items()},
                      'attempts': 3 * sum(map(len, splits.values())),
                      'accounted_before_usd': manifest['initial_accounted_usd']}))


if __name__ == '__main__':
    main()
