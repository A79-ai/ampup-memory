"""Fresh, ungraded Codex experience on every non-target base case; no reference fixes.

Only the safe task export is loaded. Historical outcomes are unverified. This is
preparation data, never an evaluation score. Interrupted work resumes saved agents.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import hashlib
import json
import os
from pathlib import Path
import sys
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from evals.adapters.swe_context import SWEContext, cmd


class History(SWEContext):
    def graded_fields(self, task, arm, prediction, directory, agent):
        if agent.get('service_error'):
            raise RuntimeError('Historical solver service failure: '+agent['service_error'])
        summary = (directory/'final.txt').read_text().strip()
        if not summary and agent['timed_out']:
            summary = 'The historical agent reached its time limit without a final summary. No successful repair is claimed.'
        if not summary and agent['returncode']==0:
            summary = 'The historical agent completed without a final summary. No successful repair is claimed.'
        if not summary:
            raise RuntimeError('Historical task has no final summary')
        row = self.tasks[task]
        return {'id': task, 'repo': row['repo'], 'base_commit': row['base_commit'],
                'problem': 'instance_id: '+task+'\nrepo: '+row['repo']+'\nproblem_statement: '+row['problem_statement'],
                'summary': summary, 'summary_verified': False,
                'trajectory': str((directory/'trajectory.jsonl').relative_to(ROOT)),
                'trajectory_sha256': hashlib.sha256((directory/'trajectory.jsonl').read_bytes()).hexdigest(),
                'agent_returncode': agent['returncode'], 'timed_out': agent['timed_out'],
                'usage': agent['usage'], 'image_id': agent['image_id']}


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--workers', type=int, default=8)
    p.add_argument('--limit', type=int)
    p.add_argument('--registry', default='swebench')
    p.add_argument('--output', type=Path, default=ROOT/'results/swe-context-history/full-v5')
    args = p.parse_args()
    data = ROOT/'swe-context-bench/data/full'
    tasks = [json.loads(l) for l in (data/'history_tasks.jsonl').read_text().splitlines()]
    targets = set((data/'full_ids.txt').read_text().splitlines())
    assert len(tasks) == 1006 and not targets & {r['instance_id'] for r in tasks}
    if args.limit: tasks = tasks[:args.limit]
    args.output.mkdir(parents=True, exist_ok=True)
    bench = {'name': 'swe-context-history', 'harness': {'timeout_s': 900, 'docker_network': 'bridge', 'reset_to_base': True, 'preserve_image_path': True, 'image_auth_wait_s': 3600,
             'data_dir': 'swe-context-bench/data/full',
             'image_template': args.registry+'/sweb.eval.x86_64.{official_id}:latest'}}
    adapter = History(bench, args.output)
    adapter.tasks = {r['instance_id']: r for r in tasks}
    adapter.preflight([{'name': 'none', 'memory': False}], {'llm': 'gpt-6-luna'}, None)
    run_manifest = {'model': 'gpt-6-luna', 'harness': 'Codex 0.161.0', 'planned': len(tasks),
                    'input_sha256': hashlib.sha256((data/'history_tasks.jsonl').read_bytes()).hexdigest(),
                    'target_overlap': [], 'reference_solutions_provided': False,
                    'workers': args.workers, 'timeout_s': 900, 'grading': 'none; historical claims unverified'}
    (args.output/'manifest.json').write_text(json.dumps(run_manifest, indent=2)+'\n')

    def one(row):
        task = row['instance_id']
        started = time.time()
        try:
            experience = adapter.run_task(task, {'name': 'none', 'memory': False}, {'llm': 'gpt-6-luna'}, None, 0)
            return {'task': task, 'status': 'complete', 'experience': experience, 'seconds': time.time()-started}
        except Exception as error:
            return {'task': task, 'status': 'infra_failure', 'error': str(error), 'seconds': time.time()-started}
        finally:
            # Source images are not used by the target grader; bound disk usage.
            cmd(['docker', 'image', 'rm', adapter.image(task)])

    rows = []
    with ThreadPoolExecutor(max_workers=args.workers) as pool:
        for future in as_completed([pool.submit(one, t) for t in tasks]):
            row = future.result(); rows.append(row)
            with (args.output/'progress.jsonl').open('a') as f: f.write(json.dumps(row)+'\n')
            print(row['task'], row['status'], f'{len(rows)}/{len(tasks)}', flush=True)
    ok = sorted((r['experience'] for r in rows if r['status']=='complete'), key=lambda r: r['id'])
    (args.output/'experiences.jsonl').write_text(''.join(json.dumps(r)+'\n' for r in ok))
    summary = {'planned': len(tasks), 'complete': len(ok), 'failures': [r for r in rows if r['status']!='complete']}
    (args.output/'summary.json').write_text(json.dumps(summary, indent=2)+'\n')
    if len(ok) != len(tasks):
        raise SystemExit('Historical corpus incomplete; inspect failures before compiling memory')


if __name__ == '__main__': main()
