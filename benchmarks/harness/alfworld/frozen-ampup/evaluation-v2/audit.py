"""Verify complete cohorts, environment rewards, prompt provenance, and provider accounting."""
from collections import Counter, defaultdict
import hashlib
import json
import math
from pathlib import Path
import sys

from run import MEMORY_PREFIX, validate

OUT = Path(__file__).resolve().parent
ROOT = OUT.parent


def main():
    split = sys.argv[1]
    manifest = json.loads((OUT / 'manifest.json').read_text())
    validate(manifest)
    if split == 'valid_unseen':
        freeze = json.loads((OUT / 'FINAL_FREEZE.json').read_text())
        for name, digest in freeze['files'].items():
            assert hashlib.sha256((OUT / name).read_bytes()).hexdigest() == digest, 'Final freeze changed: ' + name
        assert freeze['repetitions'] == 1 and freeze['games'] == 134 and freeze['attempts'] == 402
    tasks = manifest['splits'][split]
    rows = [json.loads(p.read_text()) for p in sorted((OUT / 'traces').glob('*.json'))]
    rows = [r for r in rows if r['split'] == split]
    assert len(rows) == len(tasks) * 3
    assert all(r['status'] in ('success', 'failure') for r in rows)
    assert Counter((r['task_id'], r['arm']) for r in rows) == Counter((t['task_id'], a) for t in tasks for a in manifest['arms'])
    ledger = json.loads((ROOT / 'budget-ledger.json').read_text())
    infrastructure = OUT / 'infrastructure/ledger-optimization.json'
    if split == 'valid_unseen' and infrastructure.exists():
        change = json.loads(infrastructure.read_text())
        prefix = ledger['calls'][:change['previous_call_count']]
        assert hashlib.sha256(json.dumps(prefix, sort_keys=True, separators=(',', ':')).encode()).hexdigest() == change['previous_calls_canonical_sha256']
        for name, digest in change['completed_trace_sha256'].items():
            assert hashlib.sha256((OUT / 'traces' / name).read_bytes()).hexdigest() == digest
        assert hashlib.sha256((ROOT / 'budget_gateway.py').read_bytes()).hexdigest() == change['new_gateway_sha256']
    stage = json.loads((OUT / f'{split}.cost.json').read_text())
    stage_ids = set(stage['call_ids'])
    calls = {c['generation_id']: c for c in ledger['calls'] if c['id'] in stage_ids and c.get('generation_id')}
    corpus = {json.loads(line)['id'] for line in (ROOT / 'training-runs.jsonl').read_text().splitlines()}
    grouped = defaultdict(list)
    base_prompt = (OUT / 'agent-prompt.txt').read_text()
    matched_calls = set()
    for row in rows:
        grouped[row['task_id']].append(row)
        assert 1 <= len(row['steps']) <= 50 and row['repeat'] == 0
        assert (row['status'] == 'success') == bool(row['steps'][-1].get('won'))
        assert not any(s.get('won') for s in row['steps'][:-1])
        assert all(r.get('replay_verified') for r in row.get('recoveries', []))
        memory = row['retrieval'].get('advice') or ''
        assert len(memory) <= manifest['memory_max_characters']
        if row['arm'] == 'baseline':
            assert not memory
        if row['arm'] == 'raw_history':
            assert all(r['id'] in corpus for r in row['retrieval']['selected'])
        prompt = base_prompt + ('\n\n' + MEMORY_PREFIX + memory if memory else '')
        assert hashlib.sha256(prompt.encode()).hexdigest() == row['system_prompt_sha256']
        messages = [{'role': 'system', 'content': prompt}, {'role': 'user', 'content': row['initial_observation']}]
        charges = []
        for i, step in enumerate(row['steps']):
            assert step['step'] == i + 1
            call = calls[step['generation_id']]
            assert call['id'] not in matched_calls
            matched_calls.add(call['id'])
            assert call['tag'].startswith(f"eval/{split}/{row['arm']}/{row['id']}/")
            request = json.loads((ROOT / 'model-calls' / (call['id'] + '.request.json')).read_text())
            assert request['messages'] == messages
            assert request['model'] == manifest['model'] and request['max_tokens'] == manifest['max_output_tokens']
            assert request['reasoning']['effort'] == manifest['reasoning_effort']
            assert call['usage'] == step['usage']
            charges.append(call['charged_usd'])
            messages.extend([{'role': 'assistant', 'content': step['reply']}, {'role': 'user', 'content': step['observation']}])
        assert math.isclose(sum(charges), row['usage_cost_usd'], abs_tol=1e-10)
    for paired in grouped.values():
        assert len({r['initial_observation'] for r in paired}) == 1
        baseline = next(r for r in paired if r['arm'] == 'baseline')
        memory = next(r for r in paired if r['arm'] == 'memstore')
        if not memory['retrieval'].get('advice'):
            assert baseline['system_prompt_sha256'] == memory['system_prompt_sha256']
    actor_calls = {c['id'] for c in ledger['calls'] if c['id'] in stage_ids and c['tag'].startswith('eval/') and c['status'] == 'complete'}
    assert actor_calls == matched_calls
    frozen = json.loads((ROOT / 'store-checksums.json').read_text())
    actual = {p.relative_to(ROOT / 'store').as_posix(): hashlib.sha256(p.read_bytes()).hexdigest()
              for p in (ROOT / 'store').rglob('*') if p.is_file()}
    assert actual == frozen
    accounted = sum(c.get('charged_usd', c['reserved_usd']) for c in ledger['calls'])
    assert accounted <= 23 and not any(c['status'] == 'pending' for c in ledger['calls'])
    result = {'split': split, 'games': len(tasks), 'attempts': len(rows),
              'provider_requests_matched_to_full_actor_histories': len(matched_calls),
              'paired_initial_observations_identical': True, 'rewards_match_final_environment_flags': True,
              'memory_and_actor_inputs_match_frozen_sources': True, 'original_store_files_unchanged': len(actual),
              'cumulative_accounted_usd': accounted, 'passed': True}
    (OUT / f'{split}.audit.json').write_text(json.dumps(result, indent=2) + '\n')
    print(json.dumps(result, indent=2))


if __name__ == '__main__':
    main()
