"""What Sonnet's own advice climb cost before the 480 test tests ran, at API-equivalent list price (the subscription
billed none of it), and what serving the notes costs per test.

- Practice: the agent's runs on the 60 climb-train tests in each round (v0's aip, rounds 2 and 3's practice arms),
  each row's setup.list_usd, plus the Claude Haiku 5.5 routing their get_advice made (aip's skill routing).
- Learning: memstore's advice learning (Claude Opus 5.5) and the routing climb.py made of each round's notes
  (Claude Haiku 5.5), to validation (part of `climb.py pooled`, never run) and to train for the next practice.
- The runner also ran the `files` baseline in each practice session (it runs in every session); reported apart.
- Serving: the 480 test tests' note routing (one Haiku call a test, before the run), per test.

The endpoint calls come from raw/shim.jsonl (evals/claude_shim.py's log on port 18600, used by this climb only),
split by the stage times in raw/sonnet-climb.log.

    python3 results/dolphinbench/sonnet-climb-test-480/learning_cost.py    # learning-cost.json
"""
import json
from pathlib import Path

HERE = Path(__file__).resolve().parent
D = HERE.parent
STAGES = [   # (stage, kind, from, to): local times of raw/sonnet-climb.log and the sessions' start and end lines
    ('v0 practice (aip get_advice routing)', 'practice', '2026-11-04T22:34:17', '2026-11-04T22:56:01'),
    ('round 2 learning + validation routing', 'learning', '2026-11-04T22:56:01', '2026-11-04T23:01:22'),
    ('round 2 notes routed to train', 'learning', '2026-11-04T23:01:22', '2026-11-04T23:07:16'),
    ('round 2 practice (get_advice routing)', 'practice', '2026-11-04T23:07:16', '2026-11-04T23:30:56'),
    ('round 3 learning + validation routing', 'learning', '2026-11-04T23:30:56', '2026-11-04T23:40:27'),
    ('round 3 notes routed to train', 'learning', '2026-11-04T23:40:27', '2026-11-04T23:42:15'),
    ('round 3 practice (get_advice routing)', 'practice', '2026-11-04T23:42:15', '2026-11-05T00:00:01'),
    ('round 4 learning + validation routing', 'learning', '2026-11-05T00:00:01', '2026-11-05T00:10:09'),
    ('round 4 notes routed to the 480 test tests', 'serving', '2026-11-05T00:10:09', '2026-11-05T00:34:13'),
]
PRACTICE = [('sonnet-climb-v0-train', 'aip'), ('sonnet-climb-r2-train', 'sonnet-climb-r2-practice'),
            ('sonnet-climb-r3-train', 'sonnet-climb-r3-practice')]

calls = [json.loads(l) for l in open(HERE / 'raw/shim.jsonl')]
stages = []
for name, kind, a, b in STAGES:
    got = [c for c in calls if a <= c['at'] < b]
    by = {}
    for c in got:
        m = by.setdefault(c['answered_by'], {'calls': 0, 'usd': 0.0, 'in': 0, 'out': 0})
        m['calls'] += 1
        m['usd'] += c.get('usd') or 0
        m['in'] += c.get('in') or 0
        m['out'] += c.get('out') or 0
    stages.append({'stage': name, 'kind': kind, 'usd': round(sum(m['usd'] for m in by.values()), 4),
                   'by_model': {k: dict(v, usd=round(v['usd'], 4)) for k, v in by.items()}})


def rows(session, arm):
    return [json.loads(l) for l in open(D / session / f'{arm}.jsonl')]


agent = []
for session, arm in PRACTICE:
    for a in (arm, 'files'):
        r = rows(session, a)
        usd = sum((x.get('setup') or {}).get('list_usd') or 0 for x in r)
        sc = [x['metrics']['passed'] for x in r if x['metrics'].get('passed') is not None]
        agent.append({'session': session, 'arm': a, 'runs': len(r), 'scored': len(sc),
                      'passed': round(sum(sc) / len(sc), 4) if sc else None, 'agent_usd': round(usd, 4)})

practice_agent = sum(a['agent_usd'] for a in agent if a['arm'] != 'files')
files_agent = sum(a['agent_usd'] for a in agent if a['arm'] == 'files')
endpoint = {k: round(sum(s['usd'] for s in stages if s['kind'] == k), 4) for k in ('practice', 'learning', 'serving')}
out = {
    'stages': stages, 'practice_sessions': agent,
    'learning': {
        'practice_agent_usd': round(practice_agent, 4),
        'practice_routing_usd': endpoint['practice'],
        'teacher_and_note_routing_usd': endpoint['learning'],
        'total_usd': round(practice_agent + endpoint['practice'] + endpoint['learning'], 4),
        'files_baseline_in_practice_sessions_usd': round(files_agent, 4),
    },
    'serving': {'routing_usd': endpoint['serving'], 'routing_usd_per_test': round(endpoint['serving'] / 480, 5)},
}
(HERE / 'learning-cost.json').write_text(json.dumps(out, indent=1) + '\n')
for s in stages:
    print(f"  {s['stage']:46} ${s['usd']:.3f}  " + ', '.join(f"{k} {v['calls']}" for k, v in s['by_model'].items()))
for a in agent:
    print(f"  {a['session']:24} {a['arm']:26} {a['runs']} runs  {a['passed']}  ${a['agent_usd']:.2f}")
print(json.dumps(out['learning'], indent=1), json.dumps(out['serving']))
