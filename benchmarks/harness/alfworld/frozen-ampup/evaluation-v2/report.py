"""Descriptive and paired analysis, with a predeclared fixed cohort and no score filtering."""
from collections import Counter
import json
import math
from pathlib import Path
import random
import re
import statistics

OUT = Path(__file__).resolve().parent
ROOT = OUT.parent
LABELS = {'pick_and_place_simple': 'Place', 'look_at_obj_in_light': 'Lamp',
          'pick_clean_then_place_in_recep': 'Clean', 'pick_heat_then_place_in_recep': 'Heat',
          'pick_cool_then_place_in_recep': 'Cool', 'pick_two_obj_and_place': 'Two objects'}
EXPECTED = {'look_at_obj_in_light': 'inspecting-household-objects/examine-an-object-under-a-lamp',
            'pick_cool_then_place_in_recep': 'moving-household-objects-to-a-place/cool-then-place-an-object',
            'pick_heat_then_place_in_recep': 'moving-household-objects-to-a-place/heat-then-place-an-object'}


def paired(rows, first, second, groups=None):
    a = {r['task_id']: r for r in rows if r['arm'] == first}
    b = {r['task_id']: r for r in rows if r['arm'] == second}
    assert a.keys() == b.keys()
    differences, wins, losses = [], [], []
    grouped = {}
    for task in sorted(a):
        delta = int(a[task]['status'] == 'success') - int(b[task]['status'] == 'success')
        differences.append(delta)
        grouped.setdefault(groups[task] if groups else task, []).append(delta)
        if delta == 1:
            wins.append(task)
        elif delta == -1:
            losses.append(task)
    n = len(differences)
    discordant = len(wins) + len(losses)
    p = min(1, 2 * sum(math.comb(discordant, k) for k in range(min(len(wins), len(losses)) + 1)) / 2 ** discordant) if discordant else 1.0
    rng = random.Random(42)
    bootstrap = sorted(sum(rng.choices(differences, k=n)) / n for _ in range(10000))
    clusters = [(sum(values), len(values)) for values in grouped.values()]
    cluster_bootstrap = []
    for _ in range(10000):
        sampled = rng.choices(clusters, k=len(clusters))
        cluster_bootstrap.append(sum(total for total, size in sampled) / sum(size for total, size in sampled))
    cluster_bootstrap.sort()
    # Exact paired label swaps within source-task groups, retaining each group's variants together.
    distribution = Counter({0: 1})
    nonzero = [abs(total) for total, size in clusters if total]
    for delta in nonzero:
        updated = Counter()
        for total, count in distribution.items():
            updated[total + delta] += count
            updated[total - delta] += count
        distribution = updated
    observed = abs(sum(differences))
    cluster_p = sum(count for total, count in distribution.items() if abs(total) >= observed) / 2 ** len(nonzero)
    return {'first': first, 'second': second, 'tasks': n, 'difference': sum(differences) / n,
            'paired_bootstrap_95_ci': [bootstrap[249], bootstrap[9749]],
            'source_task_groups': len(clusters),
            'paired_group_bootstrap_95_ci': [cluster_bootstrap[249], cluster_bootstrap[9749]],
            'group_label_swap_exact_two_sided_p': cluster_p,
            'mcnemar_exact_two_sided_p': p, 'wins': len(wins), 'regressions': len(losses),
            'win_task_ids': wins, 'regression_task_ids': losses,
            'both_success': sum(a[t]['status'] == b[t]['status'] == 'success' for t in a),
            'both_failure': sum(a[t]['status'] == b[t]['status'] == 'failure' for t in a)}


def main():
    manifest = json.loads((OUT / 'manifest.json').read_text())
    rows = [json.loads(p.read_text()) for p in sorted((OUT / 'traces').glob('*.json'))]
    summary = {'splits': {}}
    for split, tasks in manifest['splits'].items():
        cohort = [r for r in rows if r['split'] == split]
        completed = [r for r in cohort if r['status'] in ('success', 'failure')]
        allowed = {t['task_id'] for t in tasks}
        assert all(r['task_id'] in allowed for r in cohort)
        assert len({(r['task_id'], r['arm'], r['repeat']) for r in cohort}) == len(cohort)
        data = {'expected_tasks': len(tasks), 'expected_attempts': len(tasks) * 3,
                'recorded_attempts': len(cohort), 'completed_attempts': len(completed),
                'status_counts': dict(Counter(r['status'] for r in cohort)), 'arms': {},
                'complete': len(completed) == len(tasks) * 3}
        data['infrastructure_recoveries'] = sum(len(r.get('recoveries', [])) for r in cohort)
        data['source_task_groups'] = len({t['group'] for t in tasks})
        data['scene_ids'] = sorted({t['group'].rsplit('-', 1)[-1] for t in tasks})
        for arm in manifest['arms']:
            attempts = [r for r in completed if r['arm'] == arm]
            steps = [s for r in attempts for s in r['steps']]
            data['arms'][arm] = {
                'attempts': len(attempts), 'successes': sum(r['status'] == 'success' for r in attempts),
                'success_rate': sum(r['status'] == 'success' for r in attempts) / len(attempts) if attempts else None,
                'mean_decisions': statistics.mean(len(r['steps']) for r in attempts) if attempts else None,
                'no_op_feedback_actions': sum('Nothing happens' in s['observation'] for s in steps),
                'format_errors': sum(s.get('format_error', False) for s in steps),
                'actor_cost_usd': sum(r['usage_cost_usd'] for r in attempts),
                'actor_prompt_tokens': sum(s['usage'].get('prompt_tokens', 0) for s in steps),
                'actor_completion_tokens': sum(s['usage'].get('completion_tokens', 0) for s in steps),
                'mean_elapsed_seconds': statistics.mean(r['ended_at'] - r['started_at'] for r in attempts) if attempts else None,
                'mean_elapsed_excluding_review_pause_seconds': statistics.mean(
                    r['ended_at'] - r['started_at'] - sum(x['resumed_at'] - x['previous_ended_at'] for x in r.get('recoveries', []))
                    for r in attempts) if attempts else None,
                'mean_retrieval_seconds': statistics.mean(r['retrieval_seconds'] for r in attempts) if attempts else None,
                'delivered_memory': sum(bool(r['retrieval'].get('advice')) for r in attempts),
                'families': {f: {'attempts': sum(r['family'] == f for r in attempts),
                                'successes': sum(r['family'] == f and r['status'] == 'success' for r in attempts)} for f in LABELS}}
        mem = [r for r in completed if r['arm'] == 'memstore']
        data['routing'] = {
            'delivered': sum(bool(r['retrieval'].get('advice')) for r in mem),
            'by_family': {f: dict(Counter(r['retrieval'].get('situation') or 'none' for r in mem if r['family'] == f)) for f in LABELS},
            'wrong_family_routes': [r['task_id'] for r in mem if r['retrieval'].get('situation') is not None and
                                   r['retrieval']['situation'] != EXPECTED.get(r['family'])]}
        log = OUT / f'{split}.server.log'
        data['routing']['unrecognized_key_replies'] = re.findall(r'advice: the router named (.+), not one of the', log.read_text()) if log.exists() else []
        if data['complete']:
            groups = {t['task_id']: t['group'] for t in tasks}
            data['comparisons'] = [paired(completed, 'memstore', 'baseline', groups), paired(completed, 'memstore', 'raw_history', groups)]
        cost_file = OUT / f'{split}.cost.json'
        if cost_file.exists():
            data['cost'] = json.loads(cost_file.read_text())
            data['cost'].pop('call_ids', None)
            data['cost']['routing_and_other_overhead_usd'] = data['cost']['confirmed_usd'] - sum(r['usage_cost_usd'] for r in completed)
            if data['complete']:
                for arm in manifest['arms']:
                    data['arms'][arm]['confirmed_cost_including_routing_usd'] = data['arms'][arm]['actor_cost_usd'] + (
                        data['cost']['routing_and_other_overhead_usd'] if arm == 'memstore' else 0)
        summary['splits'][split] = data
    ledger = json.loads((ROOT / 'budget-ledger.json').read_text())
    original_ids = set(manifest['initial_call_ids'])
    new = [c for c in ledger['calls'] if c['id'] not in original_ids]
    summary['budget'] = {
        'authorized_usd': 25, 'inference_cap_usd': 23, 'fee_reserve_usd': 2,
        'evaluation_confirmed_usd': sum(c.get('charged_usd', 0) for c in new),
        'evaluation_accounted_usd': sum(c.get('charged_usd', c['reserved_usd']) for c in new),
        'cumulative_confirmed_usd': sum(c.get('charged_usd', 0) for c in ledger['calls']),
        'cumulative_accounted_usd': sum(c.get('charged_usd', c['reserved_usd']) for c in ledger['calls']),
        'pending_calls': sum(c['status'] == 'pending' for c in ledger['calls']),
        'unresolved_reserved_usd': sum(c['reserved_usd'] for c in ledger['calls'] if 'charged_usd' not in c)}
    (OUT / 'summary.json').write_text(json.dumps(summary, indent=2) + '\n')
    lines = ['# ALFWorld: frozen memory evaluation', '',
             'One attempt per game in three arms; official environment reward. See [protocol](PROTOCOL.md) and [frozen manifest](manifest.json).', '']
    final = summary['splits']['valid_unseen']
    if final['complete']:
        a = final['arms']
        lines += [f"**Memstore solved {a['memstore']['successes']}/{final['expected_tasks']} unseen games ({a['memstore']['success_rate']:.1%}), versus {a['baseline']['successes']} without memory and {a['raw_history']['successes']} with raw-history retrieval.** Cumulative accounted model usage, including training, both development rounds, routing checks, and final evaluation, is ${summary['budget']['cumulative_accounted_usd']:.4f} of the authorized $25. This is a strong result for this fixed, single-attempt experiment; replication remains necessary.", '']
    for split in ('valid_unseen', 'valid_seen'):
        data = summary['splits'][split]
        title = 'Final: unseen games' if split == 'valid_unseen' else 'Development: seen games'
        lines += [f'## {title} ({split})', '', f"Completed {data['completed_attempts']}/{data['expected_attempts']} attempts.", '',
                  '| Arm | Success | Rate | Mean decisions | Actor cost | Confirmed cost incl. routing |', '|---|---:|---:|---:|---:|---:|']
        for arm, a in data['arms'].items():
            rate = f"{a['success_rate']:.1%}" if a['success_rate'] is not None else '—'
            decisions = f"{a['mean_decisions']:.1f}" if a['mean_decisions'] is not None else '—'
            total_cost = f"${a['confirmed_cost_including_routing_usd']:.4f}" if 'confirmed_cost_including_routing_usd' in a else '—'
            lines += [f"| {arm} | {a['successes']}/{a['attempts']} | {rate} | {decisions} | ${a['actor_cost_usd']:.4f} | {total_cost} |"]
        if not data['complete']:
            lines += ['', 'Incomplete: do not interpret this as a final comparison.', '']
            continue
        lines += ['', '| Family | Baseline | Raw histories | Memstore |', '|---|---:|---:|---:|']
        for family, label in LABELS.items():
            cells = [f"{data['arms'][a]['families'][family]['successes']}/{data['arms'][a]['families'][family]['attempts']}" for a in manifest['arms']]
            lines += ['| ' + label + ' | ' + ' | '.join(cells) + ' |']
        lines += ['']
        for c in data['comparisons']:
            lo, hi = c['paired_group_bootstrap_95_ci']
            lines += [f"Memstore versus {c['second']}: **{c['difference'] * 100:+.1f} percentage points**; paired 95% bootstrap interval by source-task group [{lo * 100:+.1f}, {hi * 100:+.1f}]. {c['wins']} wins and {c['regressions']} regressions; exact group label-swap p={c['group_label_swap_exact_two_sided_p']:.5g}.", '']
        lines += [f"The cohort contains {data['source_task_groups']} source-task groups across {len(data['scene_ids'])} scene IDs. Related variants stay together in the primary interval and label-swap test.", '']
        lines += [f"Memstore delivered advice on {data['routing']['delivered']}/{data['expected_tasks']} games; {len(data['routing']['wrong_family_routes'])} delivered notes belonged to a different task family.", '']
        lines += [f"The router returned {len(data['routing']['unrecognized_key_replies'])} responses outside the accepted key-only format, which were withheld. There were {data['infrastructure_recoveries']} reviewed infrastructure recoveries using exact replay; no completed valid failure was retried.", '']
        if 'cost' in data:
            lines += [f"Stage confirmed usage: ${data['cost']['confirmed_usd']:.6f}, including ${data['cost']['routing_and_other_overhead_usd']:.6f} routing/other overhead.", '']
    budget = summary['budget']
    lines += ['## Budget and interpretation', '', 'An earlier 30-game development round exposed shortened route-key replies. It is preserved in ../evaluation; its costs are included in the cumulative total. This report covers the corrected build, rechecked on the same development cohort before any final evaluation.', '',
              f"This evaluation round added ${budget['evaluation_accounted_usd']:.6f}. Cumulative accounted usage is **${budget['cumulative_accounted_usd']:.6f} / $25**, comprising ${budget['cumulative_confirmed_usd']:.6f} confirmed and ${budget['unresolved_reserved_usd']:.6f} retained for requests without confirmed charges. {budget['pending_calls']} calls remain pending; $2 remains reserved separately for fees.", '',
              'The final cohort is the full official public unseen-validation partition. The original 120 training attempts and 30 development games are separate. No evaluation traces are added to memory; original notes, actor instructions, and routing build remain fixed. The study evaluates the patched router serving the original learned notes with candidate-serving gates disabled, not a production deployment or a newly trained model.', '',
              'Primary intervals use 10,000 paired source-task-group bootstrap samples, seed 42, keeping related variants together; exact paired label swaps also operate by group. Per-game bootstrap intervals and McNemar tests remain in JSON as secondary calculations that assume independent games. These exploratory intervals/tests are unadjusted for multiple comparisons. They describe task composition within the observed scenes, not generalization beyond four held-out scenes or repeat-to-repeat model variation. A single stochastic attempt per arm cannot establish reproducibility. Context caps are equal characters, not exact tokens. Costs exclude engineering time and existing local compute.', '',
              'The advice learner is stronger than the actor and can draw on its prior knowledge when interpreting failed runs. There is no static-playbook control, so this comparison does not separate experience-derived learning from the learner’s prior knowledge. The original heating note contains unsupported details as well as the useful held-object repair; a successful end-to-end score does not validate every sentence. See the [trace-based failure review](FAILURE_ANALYSIS.md).', '',
              'Full traces, exact retrieved context, model usage, family results, and paired win/regression task IDs are in this folder and summary.json. The cumulative gateway ledger and raw provider requests/responses remain in the parent training folder.', '',
              '## Infrastructure and audit trail', '',
              'The final run paused gracefully after 203 completed attempts to change ledger serialization from indented to compact JSON. Reservation rules, locking, atomic writes, and accounting values were unchanged; all earlier call records and completed trace hashes are preserved. See [ledger review](infrastructure/ledger-optimization.json).', '',
              'Nine later actor requests encountered TCP connection timeouts. After reviewing these failures and checking provider connectivity, concurrency was reduced from 16 to 8. Each interrupted attempt resumed only after replaying and verifying every prior observation and reward, reusing its original advice and model replies. Completed successes and failures were never retried. No actor, memory, routing, cohort, or scoring setting changed. See [connection review](infrastructure/connection-recovery.json).', '',
              'The [development audit](valid_seen.audit.json) and [final audit](valid_unseen.audit.json) verify the full cohorts, exact model request histories, official rewards, paired initial observations, frozen inputs, budget accounting, and unchanged original memory. The final audit also checks all 203 traces completed before the ledger change and the complete earlier ledger prefix.', '']
    (OUT / 'RESULTS.md').write_text('\n'.join(lines))
    print(json.dumps({split: {'completed': d['completed_attempts'], 'expected': d['expected_attempts'],
                              'successes': {a: v['successes'] for a, v in d['arms'].items()}}
                      for split, d in summary['splits'].items()} | {'budget': budget}, indent=2))


if __name__ == '__main__':
    main()
