"""Claude Opus 5.5 + files (opus-mini-1, opus-test-480) against the DolphinBench rows it sits beside: Claude Sonnet 5.5
+ files (sonnet-mini-1, sonnet-test-480) and Claude Haiku 5.5's arms (haiku-mini-4 on the mini; on the 480 test
tests, files from climb-test-check + climb-test-rest, round 4, and notes-only with the search fixes from
main-test-480). All at high effort through claude -p, judged by GPT-6 Sol.

Paired on the tests both sides scored, Opus minus the other side, with a 95% bootstrap over tests (10,000 draws,
seed 1, as final_480.py made the climb's table), the tests won and lost, and the sign test (evals.stats.sign_test).
On the 480, also the clean 410 (never in the mini). Cost per task is each row's setup.list_usd: the API-equivalent
cost claude -p reports for the agent (Anthropic's list); round 4's and notes-only's routing is not in it.

    python3 results/dolphinbench/opus-test-480/compare.py                     # compare.json
    python3 results/dolphinbench/opus-test-480/compare.py --count-excluded    # compare-count-excluded.json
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


def load(*paths):
    out = {}
    for p in paths:
        for line in open(D / p):
            r = json.loads(line)
            out[r['task']] = r
    return out


MINI = {'Opus 5.5 + files': load('opus-mini-1/files.jsonl'),
        'Sonnet 5.5 + files': load('sonnet-mini-1/files.jsonl'),
        'Haiku 5.5 + files': load('haiku-mini-4/files.jsonl'),
        'Haiku 5.5 + memstore': load('haiku-mini-4/memstore.jsonl'),
        'Haiku 5.5 + aip': load('haiku-mini-4/aip.jsonl')}
TEST = {'Opus 5.5 + files': load('opus-test-480/files.jsonl'),
        'Sonnet 5.5 + files': load('sonnet-test-480/files.jsonl'),
        'Haiku 5.5 + files': load('climb-test-check/files.jsonl', 'climb-test-rest/files.jsonl'),
        'Haiku 5.5 round 4': load('climb-test-check-r4/climb-r4-test.jsonl', 'climb-test-rest/climb-r4-rest.jsonl'),
        'Haiku 5.5 notes-only, search fixes': load('main-test-480/climb-r4-notes-test-main.jsonl')}
mini_ids = set(open(REPO / 'evals/splits/dolphinbench/mini.txt').read().split())
test_ids = set(open(REPO / 'evals/splits/dolphinbench/climb-test.txt').read().split())


COUNT_EXCLUDED = '--count-excluded' in sys.argv


def scored(rows):
    """{task: passed} over the scored runs. With --count-excluded (a sensitivity check), a run the isolation check
    excluded counts at the grade its judge gave (grader.passed): most exclusions are the agent reading its own tool
    output, which Claude Code saved outside the run's folder (~/.claude/projects/.../tool-results)."""
    out = {}
    for t, r in rows.items():
        if r['metrics'].get('passed') is not None:
            out[t] = r['metrics']['passed']
        elif COUNT_EXCLUDED and (r['error'] or '').startswith('isolation') and r['grader'].get('passed') is not None:
            out[t] = float(r['grader']['passed'])
    return out


def describe(name, rows, tasks):
    s = {t: v for t, v in scored(rows).items() if t in tasks}
    usd = [r['setup']['list_usd'] for t, r in rows.items() if t in tasks and (r.get('setup') or {}).get('list_usd')]
    solved = sum(s.values())
    return {'name': name, 'rows': len([t for t in rows if t in tasks]), 'scored': len(s),
            'passed': round(solved / len(s), 4) if s else None,
            'usd_per_task': round(sum(usd) / len(usd), 4) if usd else None,
            'usd_per_solved': round(sum(usd) / solved, 4) if usd and solved else None,
            'tokens_in_per_task': round(sum(r['tokens_in'] or 0 for t, r in rows.items() if t in tasks)
                                        / max(1, len([t for t in rows if t in tasks]))),
            'steps_per_task': round(sum(r['steps'] or 0 for t, r in rows.items() if t in tasks)
                                    / max(1, len([t for t in rows if t in tasks])), 1)}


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
for label, table, tasks in (('mini 90', MINI, mini_ids), ('test 480', TEST, test_ids),
                            ('clean 410', TEST, test_ids - mini_ids)):
    opus = table['Opus 5.5 + files']
    arms = [describe(n, r, tasks) for n, r in table.items()]
    pairs = [{'vs': n, **paired(opus, r, tasks)} for n, r in table.items() if n != 'Opus 5.5 + files']
    out[label] = {'arms': arms, 'pairs': pairs}
    print(f'\n== {label}')
    for a in arms:
        print(f"  {a['name']:36} {100 * a['passed']:5.1f}% of {a['scored']} scored ({a['rows']} rows)  "
              f"${a['usd_per_task']}/task  ${a['usd_per_solved']}/solved  {a['tokens_in_per_task']} in  "
              f"{a['steps_per_task']} steps")
    for p in pairs:
        print(f"  Opus - {p['vs']:34} {100 * p['diff']:+.1f} [{100 * p['lo']:+.1f}, {100 * p['hi']:+.1f}]  "
              f"won {p['wins']} lost {p['losses']}  sign p {p['p']:.2g}  (n={p['n']})")
(HERE / ('compare-count-excluded.json' if COUNT_EXCLUDED else 'compare.json')).write_text(json.dumps(out, indent=1) + '\n')
