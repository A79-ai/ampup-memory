"""Provide task-ID filenames for pinned cases whose filenames use different casing.

Aliases point to original case bytes; no task data or grader implementation changes.
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
REVISION = '12ad6ab14e18e9378e1e293c9edbc3f7ce43d27b'


def alias_cases(directory, task_ids):
    sources = {}
    for path in sorted(directory.glob('*.json')):
        if path.is_symlink(): continue
        task = json.loads(path.read_text())['instance_id']
        if task in sources: raise ValueError('Ambiguous case: '+task)
        sources[task] = path
    assert set(sources) == set(task_ids), 'Case inventory differs from targets'
    aliases = []
    for task in task_ids:
        source = sources[task]; target = directory/(task+'.json')
        if source.name == target.name: continue
        assert source.name.lower() == target.name.lower(), 'Unexpected filename mismatch'
        digest = hashlib.sha256(source.read_bytes()).hexdigest()
        if target.exists():
            assert hashlib.sha256(target.read_bytes()).hexdigest() == digest, 'Conflicting alias'
        else: target.symlink_to(source.name)
        assert target.read_bytes() == source.read_bytes()
        aliases.append({'task':task,'alias':target.name,'source':source.name,'sha256':digest})
    return aliases


def main():
    root = Path(__file__).resolve().parents[2]
    p = argparse.ArgumentParser(); p.add_argument('--vendor',type=Path,default=root/'swe-context-bench/vendor/SWEContextBench')
    args = p.parse_args()
    head = subprocess.check_output(['git','-C',str(args.vendor),'rev-parse','HEAD'],text=True).strip()
    assert head == REVISION
    tasks = (root/'swe-context-bench/data/full/full_ids.txt').read_text().splitlines()
    aliases = alias_cases(args.vendor/'cases/SWEContextBench Full',tasks)
    assert not subprocess.check_output(['git','-C',str(args.vendor),'diff','HEAD'])
    result = {'upstream_commit':head,'targets':len(tasks),'aliases':aliases,'tracked_case_bytes_changed':False}
    (root/'swe-context-bench/runs/full-v5').mkdir(parents=True, exist_ok=True)
    (root/'swe-context-bench/runs/full-v5/case-alias-verification.json').write_text(json.dumps(result,indent=2)+'\n')
    print(json.dumps(result))


if __name__ == '__main__': main()
