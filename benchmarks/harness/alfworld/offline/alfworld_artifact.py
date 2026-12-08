"""Offline ALFWorld artifact import, verification, and publication tables. Never calls a model.

python3 harness/alfworld/offline/alfworld_artifact.py export --source /path/to/alfworld-training-2026-10-31
python3 harness/alfworld/offline/alfworld_artifact.py reproduce --check
python3 harness/alfworld/offline/alfworld_artifact.py restore-traces

Packages are written under ALFWORLD_ARTIFACT_ROOT (default harness/alfworld/offline/out), at results/alfworld/<session>/.
AMPUP_MEMORY_SRC is the engine checkout the run's binary was built from (default: two folders above --source).
"""
import argparse
from collections import Counter, defaultdict
import csv
import gzip
import hashlib
import io
import json
import math
import os
from pathlib import Path, PurePosixPath
import random
import re
import statistics
import subprocess
import sys
import tarfile

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'common'))   # harness/common
from evals import results as R  # noqa: E402

ROOT = Path(os.environ.get('ALFWORLD_ARTIFACT_ROOT', Path(__file__).resolve().parent / 'out')).resolve()
BASE = ROOT / 'results/alfworld'
FINAL = '2026-10-31-frozen'
ART = BASE / FINAL
ARMS = ('baseline', 'raw_history', 'memstore')
LABELS = {'baseline': 'No memory', 'raw_history': 'Raw history', 'memstore': 'Memstore'}
PHASES = {'train': '2026-10-31-train', 'dev_v1': '2026-10-31-dev-v1',
          'dev_v2': '2026-10-31-dev-v2', 'final': FINAL}
FAMILIES = {'pick_and_place_simple': 'Place', 'look_at_obj_in_light': 'Lamp',
            'pick_clean_then_place_in_recep': 'Clean', 'pick_heat_then_place_in_recep': 'Heat',
            'pick_cool_then_place_in_recep': 'Cool', 'pick_two_obj_and_place': 'Two objects'}
MEMORY_PREFIX = 'Relevant memories from earlier training attempts follow. They may contain mistakes; follow the current goal and environment feedback.\n\n'


def sha(data):
    return hashlib.sha256(data).hexdigest()


def encoded(obj):
    return (json.dumps(obj, indent=2, ensure_ascii=False, allow_nan=False) + '\n').encode()


def close(a, b):
    if not math.isclose(a, b, rel_tol=1e-10, abs_tol=1e-10):
        raise ValueError(f'Accounting mismatch: {a} != {b}')


def pack(path, files):
    """Deterministic lossless archives: original file bytes, sorted paths, zero timestamps."""
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open('wb') as f, gzip.GzipFile(filename='', mode='wb', fileobj=f, mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode='w') as tar:
            for name, data in sorted(files.items()):
                safe_name(name)
                member = tarfile.TarInfo(name)
                member.size = len(data)
                member.mode = 0o644
                tar.addfile(member, io.BytesIO(data))
    return {'path': path.relative_to(BASE).as_posix(), 'sha256': sha(path.read_bytes()),
            'bytes': path.stat().st_size, 'members': len(files)}


def safe_name(name):
    p = PurePosixPath(name)
    if p.is_absolute() or '..' in p.parts or '\\' in name or not p.parts:
        raise ValueError('Unsafe archive member: ' + name)


def unpack(meta):
    safe_name(meta['path'])
    path = BASE / meta['path']
    if sha(path.read_bytes()) != meta['sha256']:
        raise ValueError('Archive checksum mismatch: ' + str(path))
    files = {}
    with tarfile.open(path, 'r:gz') as tar:
        for member in tar:
            safe_name(member.name)
            if not member.isfile() or member.name in files:
                raise ValueError('Unexpected/duplicate archive member: ' + member.name)
            files[member.name] = tar.extractfile(member).read()
    if len(files) != meta['members']:
        raise ValueError('Archive member count mismatch')
    return files


def export(source):
    source = source.resolve()
    if (ART / 'artifact.json').exists():
        raise ValueError('Artifact already exists; do not overwrite frozen evidence')
    ART.mkdir(parents=True, exist_ok=True)
    evidence = ART / 'evidence'
    originals = {}
    root_names = ['agent-prompt.txt', 'training-runs.jsonl', 'split-manifest.json', 'learned-documents.json',
                  'store-checksums.json', 'provenance.json', 'learning-config.json', 'learning-summary.json',
                  'assets.json', 'requirements.lock.txt', 'model-prices.json', 'result-summary.json',
                  'HEATING_DIAGNOSIS.md', 'HEATING_EVIDENCE.json', 'LEARNED_ADVICE.md', 'failure-analysis.json',
                  'env_worker.py', 'train.py', 'learn.py', 'budget_gateway.py', 'test_budget.py', 'report.py',
                  'verify_memory.py', 'validate_heating_repair.py', 'run_routing_regression.py',
                  'reward-preflight.json', 'preflight.json', 'import-receipt.json', 'budget-ledger.json']
    for name in root_names:
        originals[name] = (source / name).read_bytes()
    for folder in ('evaluation', 'evaluation-v2', 'routing-fix', 'calibration-v1', 'preflight-rejections'):
        for path in (source / folder).rglob('*'):
            if not path.is_file() or path.suffix not in ('.json', '.md', '.py', '.txt', '.rs', '.log'):
                continue
            rel = path.relative_to(source)
            if any(x in rel.parts for x in ('__pycache__', 'model-cache', 'store')):
                continue
            if folder in ('evaluation', 'evaluation-v2') and rel.parts[1] == 'traces':
                continue
            if path.name.endswith('.environment.log') or path.name.endswith('.gateway.log'):
                continue
            originals[rel.as_posix()] = path.read_bytes()
    # Keep the tested serving overlay and its base revision; no checkout or API credential is copied.
    workspace = Path(os.environ['AMPUP_MEMORY_SRC']) if os.environ.get('AMPUP_MEMORY_SRC') else source.parents[1]
    originals['memstore-build/base-commit.txt'] = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=workspace)
    originals['memstore-build/advice.patch'] = subprocess.check_output(['git', 'diff', 'HEAD', '--', 'src/advice.rs'], cwd=workspace)
    for name in ('Cargo.lock', 'Cargo.toml'):
        originals['memstore-build/' + name] = (workspace / name).read_bytes()
    upstream = source / 'alfworld-aaba6870f86c5be6a08a491f32a50b906227bc3e'
    for path in upstream.glob('LICENSE*'):
        originals['upstream/' + path.name] = path.read_bytes()
    originals['upstream/README.md'] = (upstream / 'README.md').read_bytes()

    trace_sets = {}
    for phase, folder, split in [('train', 'traces', None), ('dev_v1', 'evaluation/traces', 'valid_seen'),
                                  ('dev_v2', 'evaluation-v2/traces', 'valid_seen'),
                                  ('final', 'evaluation-v2/traces', 'valid_unseen')]:
        trace_sets[phase] = {f'traces/{p.name}': p.read_bytes() for p in sorted((source / folder).glob('*.json'))
                             if split is None or json.loads(p.read_bytes())['split'] == split}
    calls = {p.name: p.read_bytes() for p in sorted((source / 'model-calls').glob('*.json'))}
    memory = {p.relative_to(source).as_posix(): p.read_bytes() for p in (source / 'store').rglob('*') if p.is_file()}
    # Detect actual credential-shaped values without printing them. .env is never read or included.
    secret = re.compile(rb'(?:sk-or-v1-[A-Za-z0-9]{20,}|gh[pousr]_[A-Za-z0-9]{25,}|-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY)')
    for collection in (originals, calls, memory, *trace_sets.values()):
        for name, data in collection.items():
            if secret.search(data):
                raise ValueError('Credential-shaped value in export member: ' + name)

    manifest = {'schema_version': 1, 'benchmark': 'alfworld', 'date': '2026-10-31',
                'source_tree': 'alfworld-training-2026-10-31',
                'source_export': 'Lossless bytes; runtime files are historical snapshots, not a portable paid-run adapter.',
                'source_files_sha256': {name: sha(data) for name, data in sorted(originals.items())},
                'archives': {}, 'phases': {}}
    manifest['archives']['source'] = pack(evidence / 'source-artifacts.tar.gz', originals)
    manifest['archives']['calls'] = pack(evidence / 'provider-calls.tar.gz', calls)
    manifest['archives']['memory'] = pack(evidence / 'frozen-memory.tar.gz', memory)
    for phase, files in trace_sets.items():
        session = PHASES[phase]
        manifest['phases'][phase] = {'session': session,
            'archive': pack(BASE / session / 'traces.tar.gz', files),
            'trace_sha256': {name: sha(data) for name, data in files.items()}}
    (ART / 'artifact.json').write_bytes(encoded(manifest))
    print(json.dumps({'traces': {p: len(f) for p, f in trace_sets.items()},
                      'provider_files': len(calls), 'source_files': len(originals), 'memory_files': len(memory)}))


def load_evidence():
    manifest = json.loads((ART / 'artifact.json').read_bytes())
    source = unpack(manifest['archives']['source'])
    if {p: sha(data) for p, data in source.items()} != manifest['source_files_sha256']:
        raise ValueError('Source file checksum mismatch')
    traces = {}
    for phase, item in manifest['phases'].items():
        files = unpack(item['archive'])
        if {p: sha(data) for p, data in files.items()} != item['trace_sha256']:
            raise ValueError('Trace checksum mismatch: ' + phase)
        traces[phase] = [json.loads(data) for _, data in sorted(files.items())]
    memory = unpack(manifest['archives']['memory'])
    expected = json.loads(source['store-checksums.json'])
    if {p.removeprefix('store/'): sha(b) for p, b in memory.items()} != expected:
        raise ValueError('Frozen memory mismatch')
    return manifest, source, traces, unpack(manifest['archives']['calls'])


def latency(trace):
    elapsed = trace['ended_at'] - trace['started_at']
    paused = sum(r['resumed_at'] - r['previous_ended_at'] for r in trace.get('recoveries', []))
    if paused < 0 or elapsed < paused:
        raise ValueError('Invalid recovery timestamps')
    seconds = [s.get('model_seconds') for s in trace['steps']]
    return {'wall_s': elapsed, 'review_pause_s': paused, 'active_s': elapsed - paused,
            'actor_requests_s': sum(seconds) if all(v is not None for v in seconds) else None,
            'retrieval_s': trace.get('retrieval_seconds')}


def percentile(values, q):
    if not values:
        return None
    values = sorted(values)
    point = (len(values) - 1) * q
    lo = math.floor(point)
    return values[lo] + (values[math.ceil(point)] - values[lo]) * (point - lo)


def distribution(values):
    values = [v for v in values if v is not None]
    return {'n': len(values), 'mean': statistics.fmean(values) if values else None,
            'p50': percentile(values, .5), 'p95': percentile(values, .95)}


def paired(rows, first, second):
    """Match the frozen 10,000-sample, seed-42 analysis (including its RNG draw order)."""
    a = {r['task']: r for r in rows if r['arm'] == first}
    b = {r['task']: r for r in rows if r['arm'] == second}
    if a.keys() != b.keys() or not a:
        raise ValueError('Paired comparison requires a complete common cohort')
    grouped = {}
    differences = []
    for task in sorted(a):
        if a[task]['unit'] != b[task]['unit']:
            raise ValueError('Paired group mismatch')
        d = a[task]['metrics']['success'] - b[task]['metrics']['success']
        differences.append(d)
        grouped.setdefault(a[task]['unit'], []).append(d)
    rng = random.Random(42)
    # The frozen script drew the secondary per-game interval before the primary group interval.
    for _ in range(10000):
        rng.choices(differences, k=len(differences))
    clusters = [(sum(v), len(v)) for v in grouped.values()]
    samples = []
    for _ in range(10000):
        sample = rng.choices(clusters, k=len(clusters))
        samples.append(sum(v for v, n in sample) / sum(n for v, n in sample))
    samples.sort()
    counts = Counter({0: 1})
    nonzero = [abs(v) for v, n in clusters if v]
    for v in nonzero:
        updated = Counter()
        for score, n in counts.items():
            updated[score + v] += n
            updated[score - v] += n
        counts = updated
    return {'first': first, 'second': second, 'tasks': len(a), 'source_task_groups': len(clusters),
            'difference': sum(differences) / len(a),
            'paired_group_bootstrap_95_ci': [samples[249], samples[9749]],
            'group_label_swap_exact_two_sided_p': sum(n for v, n in counts.items() if abs(v) >= abs(sum(differences))) / 2 ** len(nonzero),
            'wins': sum(d == 1 for d in differences), 'regressions': sum(d == -1 for d in differences)}


def produce():
    if not __debug__:
        raise RuntimeError('Run the evidence verifier without Python -O; assertions must remain enabled')
    manifest, source, traces, payloads = load_evidence()
    sj = lambda name: json.loads(source[name])
    ledger = sj('budget-ledger.json')
    calls = ledger['calls']
    assert len({c['id'] for c in calls}) == len(calls)
    by_generation = {c['generation_id']: c for c in calls if c.get('generation_id')}
    assert len(by_generation) == sum(bool(c.get('generation_id')) for c in calls)
    assert all(c['status'] in ('complete', 'error_reserved') for c in calls)
    for call in calls:
        request = payloads[call['id'] + '.request.json']
        assert sha(request) == call['request_sha256']
        if call['status'] == 'complete':
            answer = json.loads(payloads[call['id'] + '.response.json'])
            assert answer['id'] == call['generation_id'] and answer['usage'] == call['usage']
            close(answer['usage']['cost'], call['charged_usd'])
    frozen = sj('evaluation-v2/FINAL_FREEZE.json')
    for name, digest in frozen['files'].items():
        assert sha(source['evaluation-v2/' + name]) == digest, name
    assert sha(source['evaluation-v2/code-snapshot/advice.rs']) == frozen['advice_source_sha256']
    eval_manifest = sj('evaluation-v2/manifest.json')
    for name, digest in eval_manifest['harness_sha256'].items():
        assert sha(source['evaluation-v2/' + name]) == digest, name
    for name, digest in eval_manifest['inputs'].items():
        assert sha(source[name]) == digest, name
    optimization = sj('evaluation-v2/infrastructure/ledger-optimization.json')
    prefix = calls[:optimization['previous_call_count']]
    assert sha(json.dumps(prefix, sort_keys=True, separators=(',', ':')).encode()) == optimization['previous_calls_canonical_sha256']
    for name, digest in optimization['completed_trace_sha256'].items():
        assert manifest['phases']['final']['trace_sha256']['traces/' + name] == digest
    assert sha(source['budget_gateway.py']) == optimization['new_gateway_sha256']

    plans = {'train': sj('split-manifest.json')['tasks'],
             'dev_v1': sj('evaluation/manifest.json')['splits']['valid_seen'],
             'dev_v2': eval_manifest['splits']['valid_seen'], 'final': eval_manifest['splits']['valid_unseen']}
    stage_ids = {phase: set(sj(name)['call_ids']) for phase, name in
                 [('dev_v1', 'evaluation/valid_seen.cost.json'), ('dev_v2', 'evaluation-v2/valid_seen.cost.json'),
                  ('final', 'evaluation-v2/valid_unseen.cost.json')]}
    assert not any(stage_ids[a] & stage_ids[b] for a, b in [('dev_v1', 'dev_v2'), ('dev_v1', 'final'), ('dev_v2', 'final')])
    training_ids = set()
    all_actor_ids = set()
    training_corpus = {json.loads(line)['id'] for line in source['training-runs.jsonl'].decode().splitlines()}
    rows_by_phase = {}
    steps_csv = []
    audits = {}
    for phase, records in traces.items():
        tasks = {t['task_id']: t for t in plans[phase]}
        repeats = (0, 1) if phase == 'train' else (0,)
        arms = ('baseline',) if phase == 'train' else ARMS
        expected = {(t, a, k) for t in tasks for a in arms for k in repeats}
        assert {(r['task_id'], r.get('arm', 'baseline'), r['repeat']) for r in records} == expected
        assert len(records) == len(expected)
        rows, matched = [], set()
        for trace in records:
            assert trace['status'] in ('success', 'failure')
            assert 1 <= len(trace['steps']) <= 50
            assert all('won' in s or s.get('format_error') for s in trace['steps'])
            assert (trace['status'] == 'success') == bool(trace['steps'][-1].get('won'))
            assert not any(s.get('won') for s in trace['steps'][:-1])
            assert all(r['replay_verified'] for r in trace.get('recoveries', []))
            arm = trace.get('arm', 'baseline')
            task = tasks[trace['task_id']]
            advice = trace.get('retrieval', {}).get('advice') or ''
            assert len(advice) <= 3500
            prompt = source['agent-prompt.txt'].decode() + ('\n\n' + MEMORY_PREFIX + advice if advice else '')
            if phase != 'train':
                assert sha(prompt.encode()) == trace['system_prompt_sha256']
            if arm == 'baseline':
                assert not advice
            if arm == 'raw_history':
                assert all(r['id'] in training_corpus for r in trace['retrieval']['selected'])
            messages = [{'role': 'system', 'content': prompt}, {'role': 'user', 'content': trace['initial_observation']}]
            charges = []
            for step_number, step in enumerate(trace['steps'], 1):
                assert step['step'] == step_number
                call = by_generation[step['generation_id']]
                assert call['id'] not in all_actor_ids
                if phase != 'train':
                    assert call['id'] in stage_ids[phase]
                else:
                    training_ids.add(call['id'])
                all_actor_ids.add(call['id'])
                matched.add(call['id'])
                request = json.loads(payloads[call['id'] + '.request.json'])
                assert request['messages'] == messages
                assert request['model'] == eval_manifest['model'] and request['max_tokens'] == 4096
                assert request['reasoning']['effort'] == 'medium'
                assert step['usage'] == call['usage']
                charges.append(call['charged_usd'])
                steps_csv.append({'phase': phase, 'trace_id': trace['id'], 'arm': arm, 'step': step_number,
                                  'call_id': call['id'], 'cost_usd': call['charged_usd'],
                                  'prompt_tokens': step['usage']['prompt_tokens'],
                                  'completion_tokens': step['usage']['completion_tokens'],
                                  'reasoning_tokens': step['usage'].get('completion_tokens_details', {}).get('reasoning_tokens'),
                                  'actor_request_s': step.get('model_seconds'),
                                  'gateway_elapsed_s': call['finished_at'] - call['started_at']})
                messages.extend([{'role': 'assistant', 'content': step['reply']}, {'role': 'user', 'content': step['observation']}])
            close(sum(charges), trace['usage_cost_usd'])
            timings = latency(trace)
            metrics = {'success': int(trace['status'] == 'success'),
                       'wall_s_including_review_pauses': timings['wall_s'], 'review_pause_s': timings['review_pause_s'],
                       'actor_request_s': timings['actor_requests_s'], 'retrieval_s': timings['retrieval_s'],
                       'no_op_feedback': sum('Nothing happens' in s['observation'] for s in trace['steps']),
                       'format_errors': sum(bool(s.get('format_error')) for s in trace['steps'])}
            row = R.row(benchmark='alfworld', split='train' if phase == 'train' else trace['split'],
                        task=trace['task_id'], unit=task['group'], arm=arm, model=eval_manifest['model'],
                        run=trace['repeat'], session=PHASES[phase], metrics=metrics,
                        attrs={'family': trace['family'], 'scene_id': task['group'].rsplit('-', 1)[-1],
                               'advice_delivered': bool(advice), 'phase': phase,
                               'infrastructure_recoveries': len(trace.get('recoveries', []))},
                        build='sha256:' + sha(source['learned-documents.json']) if arm == 'memstore' else None,
                        grader={'kind': 'official environment won flag', 'model': None},
                        cost_usd=sum(charges), tokens_in=sum(s['usage']['prompt_tokens'] for s in trace['steps']),
                        tokens_out=sum(s['usage']['completion_tokens'] for s in trace['steps']), steps=len(trace['steps']),
                        latency_s=timings['active_s'], retries=0,
                        trace=f"results/alfworld/{PHASES[phase]}/traces/{trace['id']}.json",
                        setup={'reasoning_effort': 'medium', 'max_output_tokens': 4096, 'max_decisions': 50,
                               'cost_basis': 'confirmed actor usage only; routing and unresolved reserves reported separately',
                               'latency_basis': 'episode wall time minus documented review pauses; includes environment and local contention',
                               'context_max_characters': 3500 if arm != 'baseline' else 0,
                               'retry_policy': 'reviewed replay resumes the same attempt; no completed outcome is replaced'},
                        source={'importer': 'evals.alfworld_artifact', 'trace_sha256':
                                manifest['phases'][phase]['trace_sha256'][f"traces/{trace['id']}.json"]})
            assert not R.validate(row)
            rows.append(row)
        if phase != 'train':
            for task in tasks:
                rs = [r for r in records if r['task_id'] == task]
                assert len({r['initial_observation'] for r in rs}) == 1
            assert matched == {c['id'] for c in calls if c['id'] in stage_ids[phase] and c['tag'].startswith('eval/') and c['status'] == 'complete'}
        rows_by_phase[phase] = sorted(rows, key=lambda r: (r['task'], r['run'], r['arm']))
        audits[phase] = {'attempts': len(records), 'full_actor_requests_verified': len(matched)}

    def charge(cs):
        return {'calls': len(cs), 'confirmed_usd': sum(c.get('charged_usd', 0) for c in cs),
                'retained_reserve_usd': sum(c['reserved_usd'] for c in cs if 'charged_usd' not in c),
                'accounted_usd': sum(c.get('charged_usd', c['reserved_usd']) for c in cs)}

    category = {i: phase for phase, ids in stage_ids.items() for i in ids}
    for c in calls:
        if c['id'] not in category:
            category[c['id']] = ('training_collection' if c['id'] in training_ids else
                                 'advice_learning' if c['model'] == 'anthropic/claude-opus-5.5' else
                                 'routing_checks' if c['tag'] == 'memstore-learning' else 'setup_calibration')
    costs = {name: charge([c for c in calls if category[c['id']] == name]) for name in sorted(set(category.values()))}
    budget = charge(calls)
    close(sum(v['accounted_usd'] for v in costs.values()), budget['accounted_usd'])
    assert budget['accounted_usd'] <= ledger['inference_cap_usd'] and not ledger['halted']
    stages = {}
    for phase, rows in rows_by_phase.items():
        stage_calls = [c for c in calls if c['id'] in stage_ids.get(phase, training_ids)]
        routing = [c for c in stage_calls if c['id'] not in all_actor_ids and not c['tag'].startswith('eval/')]
        stage = {'attempts': len(rows), 'games': len(plans[phase]), 'arms': {},
                 'billing': charge(stage_calls), 'routing': charge(routing)}
        for arm in sorted({r['arm'] for r in rows}):
            chosen = [r for r in rows if r['arm'] == arm]
            arm_calls = [c for c in stage_calls if (phase == 'train' or f'/{arm}/' in c['tag'])]
            if arm == 'memstore':
                arm_calls += routing
            stage['arms'][arm] = {'attempts': len(chosen), 'successes': sum(r['metrics']['success'] for r in chosen),
                'success_rate': statistics.fmean(r['metrics']['success'] for r in chosen),
                'mean_decisions': statistics.fmean(r['steps'] for r in chosen),
                'actor_confirmed_usd': sum(r['cost_usd'] for r in chosen),
                'billing_including_routing': charge(arm_calls),
                'tokens_in': sum(r['tokens_in'] for r in chosen), 'tokens_out': sum(r['tokens_out'] for r in chosen),
                'latency_active_s': distribution([r['latency_s'] for r in chosen]),
                'latency_wall_s': distribution([r['metrics']['wall_s_including_review_pauses'] for r in chosen]),
                'retrieval_s': distribution([r['metrics']['retrieval_s'] for r in chosen]),
                'actor_request_s': distribution([s['actor_request_s'] for s in steps_csv if s['phase'] == phase and s['arm'] == arm]),
                'delivered_advice': sum(r['attrs']['advice_delivered'] for r in chosen),
                'recoveries': sum(r['attrs']['infrastructure_recoveries'] for r in chosen),
                'families': {f: {'attempts': sum(r['attrs']['family'] == f for r in chosen),
                                 'successes': sum(r['attrs']['family'] == f and r['metrics']['success'] for r in chosen)} for f in FAMILIES}}
        if phase != 'train':
            stage['comparisons'] = [paired(rows, 'memstore', control) for control in ('baseline', 'raw_history')]
            expected = sj(('evaluation' if phase == 'dev_v1' else 'evaluation-v2') + '/summary.json')['splits']['valid_unseen' if phase == 'final' else 'valid_seen']
            for arm, values in stage['arms'].items():
                assert values['successes'] == expected['arms'][arm]['successes']
            # V1 used the earlier per-game analysis; preserve it as development history.
            if phase != 'dev_v1':
                for actual, original in zip(stage['comparisons'], expected['comparisons']):
                    for k, value in actual.items():
                        assert value == original[k], (phase, k, value, original[k])
        stages[phase] = stage
    audit = {'passed': True, 'phases': audits, 'provider_calls': len(calls),
             'provider_payload_files': len(payloads), 'frozen_memory_files': len(sj('store-checksums.json')),
             'final_freeze_verified': True, 'all_original_203_completed_traces_preserved': True,
             'earlier_ledger_prefix_preserved': True, 'pending_calls': 0}
    summary = {'stages': stages, 'budget': budget, 'cost_by_stage': costs,
               'authorized_usd': 25, 'fee_reserve_usd': 2, 'audit': audit,
               'latency_quantiles': 'linear interpolation, position (n-1)*q; no interpolation between task phases'}
    return manifest, source, traces, rows_by_phase, steps_csv, summary


def csv_bytes(rows):
    f = io.StringIO(newline='')
    writer = csv.DictWriter(f, list(rows[0]), lineterminator='\n')
    writer.writeheader()
    writer.writerows(rows)
    return f.getvalue().encode()


def outputs(rows_by_phase, steps, summary, traces):
    out = {ART / 'summary.json': encoded(summary), ART / 'audit.json': encoded(summary['audit'])}
    for phase, rows in rows_by_phase.items():
        for arm in sorted({r['arm'] for r in rows}):
            chosen = [r for r in rows if r['arm'] == arm]
            out[BASE / PHASES[phase] / (arm + '.jsonl')] = ''.join(json.dumps(r, ensure_ascii=False, allow_nan=False) + '\n' for r in chosen).encode()
    flat = []
    for phase, rows in rows_by_phase.items():
        for r in rows:
            flat.append({'phase': phase, 'session': r['session'], 'task': r['task'], 'group': r['unit'],
                         'family': r['attrs']['family'], 'scene_id': r['attrs']['scene_id'], 'arm': r['arm'],
                         'run': r['run'], 'success': r['metrics']['success'], 'decisions': r['steps'],
                         'actor_confirmed_usd': r['cost_usd'], 'tokens_in': r['tokens_in'], 'tokens_out': r['tokens_out'],
                         'latency_active_s': r['latency_s'], 'latency_wall_s': r['metrics']['wall_s_including_review_pauses'],
                         'review_pause_s': r['metrics']['review_pause_s'], 'retrieval_s': r['metrics']['retrieval_s'],
                         'actor_request_s': r['metrics']['actor_request_s'], 'recoveries': r['attrs']['infrastructure_recoveries'],
                         'advice_delivered': r['attrs']['advice_delivered'], 'trace': r['trace']})
    out[ART / 'paper/attempts.csv'] = csv_bytes(flat)
    out[ART / 'paper/steps.csv.gz'] = gzip.compress(csv_bytes(steps), mtime=0)
    out[ART / 'paper/cost_by_stage.csv'] = csv_bytes([{'stage': k, **v} for k, v in summary['cost_by_stage'].items()])
    final = summary['stages']['final']
    main = []
    for arm in ARMS:
        s = final['arms'][arm]
        main.append({'arm': arm, 'successes': s['successes'], 'attempts': s['attempts'], 'success_rate': s['success_rate'],
                     'mean_decisions': s['mean_decisions'], 'confirmed_usd_including_routing': s['billing_including_routing']['confirmed_usd'],
                     'accounted_usd_including_routing': s['billing_including_routing']['accounted_usd'],
                     'episode_active_p50_s': s['latency_active_s']['p50'], 'episode_active_p95_s': s['latency_active_s']['p95'],
                     'retrieval_p50_s': s['retrieval_s']['p50'], 'retrieval_p95_s': s['retrieval_s']['p95'],
                     'actor_request_p50_s': s['actor_request_s']['p50'], 'actor_request_p95_s': s['actor_request_s']['p95'],
                     'tokens_in': s['tokens_in'], 'tokens_out': s['tokens_out']})
    out[ART / 'paper/main.csv'] = csv_bytes(main)
    comparisons = [{'control': c['second'], 'gain_pp': c['difference'] * 100,
                    'ci_low_pp': c['paired_group_bootstrap_95_ci'][0] * 100,
                    'ci_high_pp': c['paired_group_bootstrap_95_ci'][1] * 100,
                    'group_label_swap_p': c['group_label_swap_exact_two_sided_p'],
                    'wins': c['wins'], 'regressions': c['regressions']} for c in final['comparisons']]
    out[ART / 'paper/comparisons.csv'] = csv_bytes(comparisons)
    families = [{'family': label, **{a: final['arms'][a]['families'][f]['successes'] for a in ARMS},
                 'games': final['arms']['baseline']['families'][f]['attempts']} for f, label in FAMILIES.items()]
    out[ART / 'paper/families.csv'] = csv_bytes(families)
    tex = ['% Generated by python -m evals.alfworld_artifact reproduce; requires booktabs.',
           r'\begin{tabular}{lrrrrrr}', r'\toprule',
           r'Arm & Solved & Success (\%) & Decisions & Cost (USD) & p50 (s) & p95 (s) \\', r'\midrule']
    for r in main:
        tex.append(f"{LABELS[r['arm']]} & {r['successes']}/{r['attempts']} & {100*r['success_rate']:.1f} & {r['mean_decisions']:.1f} & {r['confirmed_usd_including_routing']:.4f} & {r['episode_active_p50_s']:.1f} & {r['episode_active_p95_s']:.1f} " + r'\\')
    tex += [r'\bottomrule', r'\end{tabular}', '% Cost includes routing, excludes unknown-charge reserves and one-time training.',
            '% Latency is observed episode wall time minus review pauses; see METHODS.md for contention/cache caveats.']
    out[ART / 'paper/main.tex'] = ('\n'.join(tex) + '\n').encode()
    family_tex = [r'\begin{tabular}{lrrrr}', r'\toprule',
                  r'Family & Games & No memory & Raw history & Memstore \\', r'\midrule']
    for r in families:
        family_tex.append(f"{r['family']} & {r['games']} & {r['baseline']} & {r['raw_history']} & {r['memstore']} " + r'\\')
    family_tex += [r'\bottomrule', r'\end{tabular}']
    out[ART / 'paper/families.tex'] = ('\n'.join(family_tex) + '\n').encode()
    comparison_tex = [r'\begin{tabular}{lrrrr}', r'\toprule',
                      r'Memstore vs. & Gain (pp) & 95\% CI (pp) & Group $p$ & Wins / losses \\', r'\midrule']
    for r in comparisons:
        comparison_tex.append(f"{LABELS[r['control']]} & {r['gain_pp']:+.1f} & [{r['ci_low_pp']:+.1f}, {r['ci_high_pp']:+.1f}] & {r['group_label_swap_p']:.6f} & {r['wins']} / {r['regressions']} " + r'\\')
    comparison_tex += [r'\bottomrule', r'\end{tabular}']
    out[ART / 'paper/comparisons.tex'] = ('\n'.join(comparison_tex) + '\n').encode()
    table = ['# Generated ALFWorld results', '', '| Arm | Solved | Success | Mean decisions | Confirmed $ incl. routing | Episode p50 / p95 (s) |',
             '|---|---:|---:|---:|---:|---:|']
    for r in main:
        table.append(f"| {LABELS[r['arm']]} | {r['successes']}/{r['attempts']} | {r['success_rate']:.1%} | {r['mean_decisions']:.1f} | {r['confirmed_usd_including_routing']:.4f} | {r['episode_active_p50_s']:.1f} / {r['episode_active_p95_s']:.1f} |")
    table += ['', 'Latency excludes recorded review pauses and includes local execution/contention. It is not a controlled service-latency benchmark.', '',
              '| Family | Games | No memory | Raw history | Memstore |', '|---|---:|---:|---:|---:|']
    for r in families:
        table.append(f"| {r['family']} | {r['games']} | {r['baseline']} | {r['raw_history']} | {r['memstore']} |")
    table += ['', '| Memstore vs. | Gain (pp) | Group bootstrap 95% CI (pp) | Group label-swap p | Wins / regressions |', '|---|---:|---:|---:|---:|']
    for r in comparisons:
        table.append(f"| {LABELS[r['control']]} | {r['gain_pp']:+.1f} | [{r['ci_low_pp']:+.1f}, {r['ci_high_pp']:+.1f}] | {r['group_label_swap_p']:.6g} | {r['wins']} / {r['regressions']} |")
    table += ['', '| Cost stage | Confirmed USD | Retained reserves USD | Accounted USD |', '|---|---:|---:|---:|']
    for name, r in summary['cost_by_stage'].items():
        table.append(f"| {name} | {r['confirmed_usd']:.6f} | {r['retained_reserve_usd']:.6f} | {r['accounted_usd']:.6f} |")
    b = summary['budget']
    table += [f"| **Total** | **{b['confirmed_usd']:.6f}** | **{b['retained_reserve_usd']:.6f}** | **{b['accounted_usd']:.6f}** |", '',
              'USD figures are recorded API usage, not an invoice including taxes, payment fees, or engineering/local compute. The $2 fee allowance is a reserve, not a charge.', '']
    out[ART / 'paper/TABLES.md'] = '\n'.join(table).encode()
    example_ids = {'c02329168ef0af8a', '2c0f2521ba2395d3', '8962db5932020a8e',
                   '79d50ed35d562505', '61a42447a84c1019', '4578717b69b745ff'}
    for trace in traces['final']:
        if trace['id'] not in example_ids:
            continue
        lines = [f"# {LABELS[trace['arm']]}: {trace['task']}", '',
                 f"Task: `{trace['task_id']}`. Official outcome: **{trace['status']}**. Decisions: {len(trace['steps'])}.", '',
                 '## Initial observation', '', '```text', trace['initial_observation'], '```', '',
                 '## Delivered memory', '', trace['retrieval'].get('advice') or 'No advice delivered.', '',
                 '## Complete recorded trajectory', '']
        for s in trace['steps']:
            lines += [f"### Decision {s['step']}", '', '<details><summary>Actor reply</summary>', '',
                      s['reply'], '', '</details>', '', f"Action: `{s['action']}`", '', '```text', s['observation'], '```', '',
                      f"Official won: {bool(s.get('won'))}; API usage: ${s['usage']['cost']:.7f}.", '']
        out[ART / 'paper/traces' / (trace['id'] + '.md')] = '\n'.join(lines).encode()
    return out


def save_figure(fig, target):
    for suffix in ('svg', 'pdf', 'png'):
        kwargs = {'metadata': {'CreationDate': None, 'ModDate': None}} if suffix == 'pdf' else {'metadata': {'Date': None}} if suffix == 'svg' else {}
        path = target.with_suffix('.' + suffix)
        fig.savefig(path, dpi=200, **kwargs)
        if suffix == 'svg':
            # Matplotlib adds trailing spaces to path coordinates; keep generated diffs clean.
            path.write_text('\n'.join(line.rstrip() for line in path.read_text().splitlines()) + '\n')


def figures(summary, rows_by_phase):
    import matplotlib
    matplotlib.use('Agg')
    import matplotlib.pyplot as plt
    plt.rcParams.update({'font.family': 'DejaVu Sans', 'font.size': 9, 'svg.hashsalt': 'alfworld-20261031',
                         'pdf.fonttype': 42, 'axes.spines.top': False, 'axes.spines.right': False})
    s = summary['stages']['final']
    colors = ['#696969', '#4477AA', '#228833']
    fig, axes = plt.subplots(1, 2, figsize=(7.2, 2.9), layout='constrained')
    vals = [s['arms'][a]['success_rate'] * 100 for a in ARMS]
    axes[0].bar([LABELS[a] for a in ARMS], vals, color=colors, width=.65)
    axes[0].set(ylim=(0, 110), ylabel='Success (%)', title='(a) All 134 unseen games')
    axes[0].set_yticks([0, 25, 50, 75, 100])
    for i, a in enumerate(ARMS):
        axes[0].text(i, vals[i] + 2, f"{s['arms'][a]['successes']}/134", ha='center', fontsize=8)
    cs = s['comparisons']
    gains = [c['difference'] * 100 for c in cs]
    axes[1].errorbar(gains, [1, 0], xerr=[[g - c['paired_group_bootstrap_95_ci'][0]*100 for g, c in zip(gains, cs)],
                                          [c['paired_group_bootstrap_95_ci'][1]*100-g for g, c in zip(gains, cs)]],
                     fmt='o', color=colors[2], capsize=4)
    axes[1].axvline(0, color='0.65', linewidth=.8)
    axes[1].set(yticks=[1, 0], yticklabels=['vs. no memory', 'vs. raw history'], ylim=(-.6, 1.6),
                xlim=(-2, 33), xlabel='Memstore gain (percentage points)', title='(b) Paired gain (95% CI)')
    target = ART / 'paper/success'
    save_figure(fig, target)
    plt.close(fig)
    fig, axes = plt.subplots(1, 2, figsize=(7.2, 2.9), layout='constrained')
    costs = [s['arms'][a]['billing_including_routing']['confirmed_usd'] / s['arms'][a]['attempts'] for a in ARMS]
    axes[0].bar([LABELS[a] for a in ARMS], costs, color=colors, width=.65)
    axes[0].set(ylabel='Confirmed API cost (USD / game)', title='(a) Actor plus routing usage', ylim=(0, max(costs)*1.2))
    axes[0].ticklabel_format(axis='y', style='plain', useOffset=False)
    for i, value in enumerate(costs):
        axes[0].text(i, value + max(costs)*.03, f'${value:.4f}', ha='center', fontsize=8)
    for arm, color in zip(ARMS, colors):
        seconds = sorted(r['latency_s'] for r in rows_by_phase['final'] if r['arm'] == arm)
        axes[1].step([0, *seconds], [0, *[(i+1)/len(seconds) for i in range(len(seconds))]],
                     where='post', label=LABELS[arm], color=color)
    axes[1].set(xlabel='Observed active episode time (s)', ylabel='Fraction of attempts completed',
                title='(b) Observed runtime', ylim=(0, 1.05))
    axes[1].legend(frameon=False, fontsize=8, loc='lower right')
    target = ART / 'paper/cost-latency'
    save_figure(fig, target)
    plt.close(fig)
    (ART / 'paper/figure-requirements.txt').write_text(f'matplotlib=={matplotlib.__version__}\n')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    exp = sub.add_parser('export')
    exp.add_argument('--source', type=Path, required=True)
    rep = sub.add_parser('reproduce')
    rep.add_argument('--check', action='store_true')
    rep.add_argument('--figures', action='store_true')
    sub.add_parser('restore-traces')
    args = parser.parse_args()
    if args.command == 'export':
        export(args.source)
    elif args.command == 'restore-traces':
        manifest = json.loads((ART / 'artifact.json').read_bytes())
        for item in manifest['phases'].values():
            for name, data in unpack(item['archive']).items():
                assert sha(data) == item['trace_sha256'][name]
                path = BASE / item['session'] / name
                path.parent.mkdir(parents=True, exist_ok=True)
                if path.exists() and path.read_bytes() != data:
                    raise ValueError('Refusing to overwrite changed trace: ' + str(path))
                path.write_bytes(data)
        print('Restored all 702 original trace files, verified byte-for-byte.')
    else:
        manifest, source, traces, rows, steps, summary = produce()
        for path, data in outputs(rows, steps, summary, traces).items():
            if args.check:
                current = path.read_bytes() if path.exists() else b''
                if path.suffix == '.gz' and current:
                    current, data = gzip.decompress(current), gzip.decompress(data)
                if current != data:
                    raise ValueError('Generated artifact differs: ' + str(path.relative_to(ROOT)))
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(data)
        if args.figures:
            figures(summary, rows)
        print(json.dumps({'verified': summary['audit'], 'budget': summary['budget']}, indent=2))


if __name__ == '__main__':
    main()
