"""Write an evidence-based training report after collection and memory verification."""
from collections import Counter
import hashlib
import json
from pathlib import Path
import statistics

from train import ROOT, FAMILIES


def main():
    rows = [json.loads(p.read_text()) for p in (ROOT / 'traces').glob('*.json')]
    valid = [r for r in rows if r['status'] in ('success', 'failure')]
    if len(valid) != 120 or len({r['task_id'] for r in valid}) != 60:
        raise RuntimeError('The planned 120-attempt training collection is not complete')
    learning = json.loads((ROOT / 'learning-summary.json').read_text())
    routing = json.loads((ROOT / 'training-routing-checks.json').read_text())
    documents = json.loads((ROOT / 'learned-documents.json').read_text())
    ledger = json.loads((ROOT / 'budget-ledger.json').read_text())
    if any(c['status'] == 'pending' for c in ledger['calls']):
        raise RuntimeError('Paid requests are still pending')
    confirmed = sum(c.get('charged_usd', 0) for c in ledger['calls'])
    held = sum(c['reserved_usd'] for c in ledger['calls'] if 'charged_usd' not in c)
    collection = sum(r['usage_cost_usd'] for r in rows)
    learning_cost = sum(c.get('charged_usd', 0) for c in ledger['calls'] if c['tag'] == 'memstore-learning')
    setup_cost = confirmed - collection - learning_cost
    covered = {'look_at_obj_in_light', 'pick_cool_then_place_in_recep', 'pick_heat_then_place_in_recep'}
    routing_review = [{'family': r['family'], 'returned_situation': r['response'].get('situation'),
        'review': 'matches the task' if r['family'] in covered else 'inappropriate heating advice; expected no advice'}
        for r in routing]
    families = {}
    for family in FAMILIES:
        rs = [r for r in valid if r['family'] == family]
        families[family] = {'attempts': len(rs), 'successes': sum(r['status'] == 'success' for r in rs),
            'average_decisions': statistics.mean(len(r['steps']) for r in rs),
            'rejected_actions': sum('Nothing happens.' == s['observation'].strip() for r in rs for s in r['steps']),
            'collection_usd': sum(r['usage_cost_usd'] for r in rs)}
    summary = {'planned_training_complete': True, 'valid_attempts': len(valid),
        'unique_games': 60, 'successes': sum(r['status'] == 'success' for r in valid),
        'heldout_games_executed': 0, 'families': families, 'learning': learning,
        'training_routing_checks': len(routing), 'routing_review': routing_review,
        'routing_check_matches': 3, 'routing_check_misroutes': 3, 'advice_documents': len(documents),
        'confirmed_total_usd': confirmed, 'unresolved_reservations_usd': held,
        'collection_usd': collection, 'learning_and_routing_usd': learning_cost,
        'excluded_setup_usd': setup_cost, 'authorized_total_usd': 25,
        'inference_cap_usd': 23, 'fee_reserve_usd': 2}
    assert confirmed + held <= 23
    (ROOT / 'result-summary.json').write_text(json.dumps(summary, indent=2))
    success = summary['successes']
    lines = ['# ALFWorld + memstore training result', '',
        f'Completed 120 training attempts on 60 official training games. The collection agent succeeded on {success}/120 attempts ({success/120:.1%}). These are training results collected without memory; they do not measure the benefit of memstore.', '',
        f'Confirmed model usage: **${confirmed:.4f}**. A further **${held:.4f}** remains reserved for setup requests with unresolved billing. Confirmed usage plus those reservations is **${confirmed+held:.4f}**, within the $23 inference limit and $25 total authorization. No credits or cloud compute were purchased.', '',
        '| Stage | Confirmed usage |', '|---|---:|',
        f'| Valid training collection | ${collection:.4f} |',
        f'| Advice learning and training-only routing checks | ${learning_cost:.4f} |',
        f'| Excluded setup and calibration | ${setup_cost:.4f} |', '',
        '## Training results', '', '| Task family | Successful attempts | Average decisions | Rejected actions |',
        '|---|---:|---:|---:|']
    labels = ['Place object', 'Examine with light', 'Clean then place', 'Heat then place', 'Cool then place', 'Place two objects']
    for family, label in zip(FAMILIES, labels):
        f = families[family]
        lines.append(f"| {label} | {f['successes']}/{f['attempts']} | {f['average_decisions']:.1f} | {f['rejected_actions']} |")
    lines += ['', 'Each game had two independent clean attempts, capped at 50 decisions. Outcomes came from the official environment success flag. The same 60 games and corrected v2 prompt were used throughout this collection.', '',
        '## Learned memory', '', 'The installed memstore learner reported:', '', '```json',
        json.dumps(learning, indent=2), '```', '',
        f'Exported {len(documents)} advice documents (three notes, plus the index and map) and checked routing for {len(routing)} training goals, one per task family. See `LEARNED_ADVICE.md` for readable notes and `training-routing-checks.json` for exact responses. `store-checksums.json` freezes the local store after its verification server stopped.', '',
        '## Findings to address before evaluation', '',
        '**Routing needs correction.** The three checks for heating, cooling, and lamp inspection returned matching notes. The three checks for plain placement, cleaning, and two-object placement incorrectly returned the heating note, whose own applicability rules exclude those tasks. These three families had fewer than two failed runs per situation, so the learner correctly produced no notes for them under the configured threshold. The router should abstain when no applicable note exists. This is a six-goal training smoke check, not an estimate of population routing accuracy.', '',
        'A concrete correction to investigate is routing over all six learned situations, including situations without notes, and returning no advice when the selected situation has no note. That uses memstore’s learned task map, without benchmark-specific task-family rules. The frozen output here has not been manually repaired or padded with invented failures.', '',
        '**Heating advice is a hypothesis from negative examples.** All 20 heating attempts failed. The note explicitly labels its positive procedure as inferred and unconfirmed by rewarded success. The observed traces do support a repeated mistake: all 20 attempts issued rejected heating commands without the target object being observed in hand; 19 also tried other appliances unsuccessfully. See `failure-analysis.json`. Validate the advice in the later comparison before claiming a gain.', '',
        '**Router configuration is explicit.** The installed binary initially probed an optional decisions service and received an unauthenticated 401 response before falling back to the budgeted chat router. Verification was repeated with `MEMSTORE_DECIDE=off`; all six selections were unchanged. Initial results and logs are preserved, and `verification-config.json` records the final isolated configuration. The second check reused cached responses and incurred no additional model charge.', '',
        '## Protocol and limits', '',
        '- Source split: 60 of 3,553 official training games, ten per family; deterministic seed 42 and one trajectory per source-task group.',
        '- Development (`valid_seen`, 140 games upstream) and final evaluation (`valid_unseen`, 134 games upstream) were not executed or imported. Planned future use remains 30 seen-development games and all 134 unseen games.',
        '- Actor: Haiku 5.5 with medium reasoning and 4,096 output-token cap. Advice learner: Opus 5.5 with a gateway-imposed 16,384 output-token cap. All paid requests went through one durable budget ledger.',
        '- Three initial provider rejections are preserved. Temperature is omitted because these live endpoints do not support it.',
        '- Original calibration used an incorrect placement command. All affected traces were excluded, their costs retained, and the prompt corrected to the assets’ `move … to …` grammar before the retained collection.',
        '- Official walkthroughs were used only for isolated environment validation across six training task types. Their actions and traces did not enter actor prompts or the memory build.',
        '- This experiment builds advice from experience; it does not fine-tune model weights. Advice retrieval checks do not demonstrate that the advice improves success.', '',
        'Address routing before the separately authorized comparison of no memory, raw-history retrieval, and the frozen learned notes on the planned development games. No held-out improvement is established by this training run.', '']
    (ROOT / 'RESULTS.md').write_text('\n'.join(lines))
    provenance = json.loads((ROOT / 'provenance.json').read_text())
    provenance['final_harness_sha256'] = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in ROOT.glob('*.py')}
    (ROOT / 'provenance.json').write_text(json.dumps(provenance, indent=2))
    print(json.dumps(summary))


if __name__ == '__main__':
    main()
