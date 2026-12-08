"""Export the entire pinned target split, without solutions or grading metadata."""
import argparse
import hashlib
import json
import subprocess
from pathlib import Path

from prepare import REVISION

BASE = Path(__file__).resolve().parents[1]
FIELDS = ('instance_id', 'repo', 'base_commit', 'problem_statement')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--vendor', type=Path, default=BASE/'vendor/SWEContextBench')
    parser.add_argument('--experience-parquet', type=Path, default=BASE/'.cache/full/experience.parquet')
    args = parser.parse_args()
    revision = subprocess.check_output(['git', '-C', str(args.vendor), 'rev-parse', 'HEAD'], text=True).strip()
    if revision != REVISION:
        raise SystemExit(f'Expected {REVISION}, got {revision}')
    output = BASE/'data/full'
    output.mkdir(parents=True, exist_ok=True)
    splits = {}
    for name in ('Lite', 'Verified', 'Multilingual', 'Full'):
        rows = [json.loads(p.read_text()) for p in sorted((args.vendor/f'cases/SWEContextBench {name}').glob('*.json')) if not p.is_symlink()]
        ids = sorted(r['instance_id'] for r in rows)
        assert len(ids) == len(set(ids)) and ids
        splits[name.lower()] = ids
        (output/f'{name.lower()}_ids.txt').write_text(''.join(i+'\n' for i in ids))
        if name == 'Full':
            tasks = [{k: row[k] for k in FIELDS} for row in rows]
    assert len(tasks) == 357
    assert set(splits['full']) == set().union(*(set(splits[s]) for s in ('lite', 'verified', 'multilingual')))
    (output/'tasks.jsonl').write_text(''.join(json.dumps(t)+'\n' for t in tasks))
    import pyarrow.parquet as pq
    experience_sha = hashlib.sha256(args.experience_parquet.read_bytes()).hexdigest()
    assert experience_sha == 'e10d452123257fabc604e77985e34184ad7504788106ee3ac3e7e8f621303610'
    historical = pq.read_table(args.experience_parquet).to_pylist()
    assert len(historical) == len({r['instance_id'] for r in historical}) == 1007
    excluded = sorted({r['instance_id'] for r in historical} & set(splits['full']))
    safe_history = sorted(({k:r[k] for k in FIELDS} for r in historical if r['instance_id'] not in excluded), key=lambda r:r['instance_id'])
    assert len(safe_history)==1006
    (output/'history_tasks.jsonl').write_text(''.join(json.dumps(r)+'\n' for r in safe_history))
    manifest = {'upstream': 'https://github.com/jiayuanz3/SWEContextBench', 'commit': revision,
                'tasks': len(tasks), 'repositories': len({t['repo'] for t in tasks}),
                'split_counts': {k: len(v) for k, v in splits.items()},
                'planned_arms': 5, 'planned_attempts': 5*len(tasks),
                'readme_target_count': 362, 'readme_count_difference': 5,
                'historical_tasks':len(safe_history),'historical_pool_rows':len(historical),
                'excluded_historical_ids':excluded,
                'history_source':{'url':'https://huggingface.co/datasets/jiayuanz3/SWEContextBench/resolve/main/data/SWEContextBench_Experience.parquet',
                                  'sha256':experience_sha},
                'files': {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in sorted(output.iterdir()) if p.name != 'manifest.json'}}
    (output/'manifest.json').write_text(json.dumps(manifest, indent=2)+'\n')
    print(json.dumps(manifest, indent=2))


if __name__ == '__main__':
    main()
