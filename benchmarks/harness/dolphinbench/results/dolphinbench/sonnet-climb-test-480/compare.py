"""Claude Sonnet 5.5 with memstore notes learned from Sonnet's own runs (sonnet-climb-test-480) against the DolphinBench
rows it sits beside on the climb's 480 test tests: Sonnet 5.5 + files (this session's, and sonnet-test-480), Opus 5.5
+ files (opus-test-480), and Haiku 5.5 notes-only with the search fixes (main-test-480), whose notes were learned
from Haiku's own runs and served the same way. All at high effort through claude -p, judged by GPT-6 Sol.

Paired on the tests both sides scored, Sonnet + notes minus the other side, with a 95% bootstrap over tests (10,000
draws, seed 1, as opus-test-480/compare.py and final_480.py), the tests won and lost, and the sign test. Also on the
clean 410 (never in the mini). Cost per task is each row's setup.list_usd (the API-equivalent cost claude -p reports
for the agent), plus, for a notes arm, the note's routing: one Claude Haiku 5.5 call a test, made once before the
run (learning_cost.py reads it from the endpoint's log; Haiku's notes-only routing was $0.0005 a task).

    python3 results/dolphinbench/sonnet-climb-test-480/compare.py                    # compare.json
    python3 results/dolphinbench/sonnet-climb-test-480/compare.py --count-excluded   # compare-count-excluded.json
"""
import json
from pathlib import Path
import random
import sys

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
D = REPO / 'results/dolphinbench'
sys.path.insert(0, str(REPO))
from evals.stats import sign_test  # noqa: E402

COUNT_EXCLUDED = '--count-excluded' in sys.argv
ROUTING = json.loads((HERE / 'learning-cost.json').read_text())['serving']['routing_usd_per_test'] \
    if (HERE / 'learning-cost.json').exists() else 0.0


def load(*paths):
    out = {}
    for p in paths:
        for line in open(D / p):
            r = json.loads(line)
            out[r['task']] = r
    return out


ME = 'Sonnet 5.5 + own notes (round 4)'
TEST = {ME: load('sonnet-climb-test-480/sonnet-climb-r4-notes-test-main.jsonl'),
        'Sonnet 5.5 + files, same session': load('sonnet-climb-test-480/files.jsonl'),
        'Sonnet 5.5 + files (sonnet-test-480)': load('sonnet-test-480/files.jsonl'),
        'Opus 5.5 + files': load('opus-test-480/files.jsonl'),
        'Haiku 5.5 notes-only, search fixes': load('main-test-480/climb-r4-notes-test-main.jsonl')}
EXTRA = {ME: ROUTING, 'Haiku 5.5 notes-only, search fixes': 0.0005}   # routing per test, on top of the agent
mini_ids = set(open(REPO / 'evals/splits/dolphinbench/mini.txt').read().split())
test_ids = set(open(REPO / 'evals/splits/dolphinbench/climb-test.txt').read().split())


def scored(rows):
    """{task: passed} over the scored runs; with --count-excluded, a run the isolation check excluded counts at the
    grade its judge gave (grader.passed)."""
    out = {}
    for t, r in rows.items():
        if r['metrics'].get('passed') is not None:
            out[t] = r['metrics']['passed']
        elif COUNT_EXCLUDED and (r['error'] or '').startswith('isolation') and (r.get('grader') or {}).get('passed') is not None:
            out[t] = float(r['grader']['passed'])
    return out


def describe(name, rows, tasks):
    s = {t: v for t, v in scored(rows).items() if t in tasks}
    usd = [r['setup']['list_usd'] + EXTRA.get(name, 0.0) for t, r in rows.items()
           if t in tasks and (r.get('setup') or {}).get('list_usd')]
    solved = sum(s.values())
    n = max(1, len([t for t in rows if t in tasks]))
    return {'name': name, 'rows': len([t for t in rows if t in tasks]), 'scored': len(s),
            'passed': round(solved / len(s), 4) if s else None,
            'usd_per_task': round(sum(usd) / len(usd), 4) if usd else None,
            'usd_per_solved': round(sum(usd) / solved, 4) if usd and solved else None,
            'tokens_in_per_task': round(sum(r['tokens_in'] or 0 for t, r in rows.items() if t in tasks) / n),
            'steps_per_task': round(sum(r['steps'] or 0 for t, r in rows.items() if t in tasks) / n, 1)}


def paired(x, y, tasks):
    px, py = scored(x), scored(y)
    t = sorted(k for k in tasks if k in px and k in py)
    d = [px[k] - py[k] for k in t]
    random.seed(1)
    bs = sorted(sum(random.choice(d) for _ in d) / len(d) for _ in range(10000))
    w, l = sum(v > 0 for v in d), sum(v < 0 for v in d)
    return {'n': len(t), 'diff': sum(d) / len(d), 'lo': bs[250], 'hi': bs[9749], 'wins': w, 'losses': l,
            'p': sign_test(w, l), 'won': [k for k, v in zip(t, d) if v > 0], 'lost': [k for k, v in zip(t, d) if v < 0]}


out = {}
for label, tasks in (('test 480', test_ids), ('clean 410', test_ids - mini_ids)):
    me = TEST[ME]
    arms = [describe(n, r, tasks) for n, r in TEST.items()]
    pairs = [{'vs': n, **paired(me, r, tasks)} for n, r in TEST.items() if n != ME]
    # the two Sonnet + files runs against each other: how much Sonnet alone moves from one run to the next
    pairs.append({'vs': 'Sonnet + files same session - Sonnet + files (sonnet-test-480)',
                  **paired(TEST['Sonnet 5.5 + files, same session'], TEST['Sonnet 5.5 + files (sonnet-test-480)'], tasks)})
    out[label] = {'arms': arms, 'pairs': pairs}
    print(f'\n== {label}')
    for a in arms:
        print(f"  {a['name']:38} {100 * a['passed']:5.1f}% of {a['scored']} scored ({a['rows']} rows)  "
              f"${a['usd_per_task']}/task  ${a['usd_per_solved']}/solved  {a['tokens_in_per_task']} in  "
              f"{a['steps_per_task']} steps")
    for p in pairs:
        who = p['vs'] if ' - ' in p['vs'] else f"notes - {p['vs']}"
        print(f"  {who:62} {100 * p['diff']:+.1f} [{100 * p['lo']:+.1f}, {100 * p['hi']:+.1f}]  "
              f"won {p['wins']} lost {p['losses']}  sign p {p['p']:.2g}  (n={p['n']})")
(HERE / ('compare-count-excluded.json' if COUNT_EXCLUDED else 'compare.json')).write_text(json.dumps(out, indent=1) + '\n')
