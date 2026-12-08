"""The full reruns of the Lite minis' arms (BRIEF-full, row `swe`): each arm against `none` and goal against no goal,
paired, with the mini's number beside each.

    python3 swe-context-bench/scripts/report_full_arms.py <session> [--json out.json]

**The headline is the 220 targets with no same-PR historical task.** 137 of Full's 357 targets were fixed by the pull
request a historical task is named after; every memory arm can reach what was learned from or written about that task
(evals/advice/swe-context-bench/full/README.md, "Own fix"). Each table is also given on all 357 (the benchmark's own
definition), on the 137, and on the 357 without the 24 targets whose same-PR task has the same issue text
(own_fix.sets(), from the repo's data).

Accuracy is over the task runs every arm of the session scored (evals.stats.common_cells): an infrastructure failure
is left out of every arm alike and counted as failed, never as wrong. A task's runs are averaged first; each interval
is the repo's paired bootstrap by task (evals.stats.paired, 95%), with the tasks won and lost and the sign test's p.
Cost per task run is what OpenRouter charged (cost_usd), over the arm's scored rows.

The mini's number is the same arm against its own session's `none` on Lite, paired over the task runs both scored,
on Lite's 67 targets with no same-PR historical task (and on all 99, which include the overlap): `none`,
`ampup-goal-notes` and `ampup-nogoal-notes` from 2026-10-21-swe-split (99 x 2), `openviking` from
2026-10-21-mini-swe-4arms (99 x 1) and `openviking-learned` from 2026-10-21-mini-swe-ovlearned (99 x 1).
"""
import argparse
import collections
import glob
import json
import os
from pathlib import Path
import statistics
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT/'evals'/'advice'/'swe-context-bench'/'full'))
from evals import infra, results as R, stats as S   # noqa: E402
import own_fix   # noqa: E402

BENCH, LITE_BENCH, METRIC = 'swe-context-bench-full', 'swe-context-bench', 'resolved'
ARMS = ['none', 'openviking', 'openviking-learned', 'ampup-goal-notes', 'ampup-nogoal-notes']
MINI = {'none': '2026-10-21-swe-split', 'ampup-goal-notes': '2026-10-21-swe-split',
        'ampup-nogoal-notes': '2026-10-21-swe-split', 'openviking': '2026-10-21-mini-swe-4arms',
        'openviking-learned': '2026-10-21-mini-swe-ovlearned'}
CONTRASTS = [   # (base, arm, label, the mini's session when both ran in one)
    ('ampup-nogoal-notes', 'ampup-goal-notes', 'goal − no goal (notes)', '2026-10-21-swe-split'),
    ('openviking', 'openviking-learned', 'OpenViking learned − OpenViking', None),
    ('openviking-learned', 'ampup-goal-notes', 'AmpUp goal notes − OpenViking learned', None),
    ('openviking-learned', 'ampup-nogoal-notes', 'AmpUp no-goal notes − OpenViking learned', None),
]
DATA = ROOT/'swe-context-bench'/'data'/'full'


def ids(name):
    return {l.strip() for l in open(DATA/name) if l.strip()}


SPLIT = own_fix.sets()
LITE = ids('lite_ids.txt')
CLEAN = set(SPLIT['without_same_pr'])
SETS = {   # name -> targets; the first is the headline
    'no same-PR task (220)': CLEAN,
    'all (357)': set(SPLIT['all']),
    'same-PR task (137)': set(SPLIT['same_pr']),
    'all but the 24 same-issue (333)': set(SPLIT['all']) - set(SPLIT['same_issue']),
}
SUBSETS = {'Lite': LITE, 'outside Lite': ids('full_ids.txt') - LITE,
           'Verified': ids('verified_ids.txt'), 'Multilingual': ids('multilingual_ids.txt')}
MINI_SETS = {'Lite, no same-PR task (67)': LITE & CLEAN, 'Lite, all (99)': LITE}


def pick(c):
    return c and {k: c[k] for k in ('diff', 'lo', 'hi', 'wins', 'losses', 'n', 'p', 'base', 'arm')}


def fmt(c):
    if not c:
        return '–', '–'
    return (f"{100 * c['diff']:+.1f} [{100 * c['lo']:+.1f}, {100 * c['hi']:+.1f}]", f"{c['wins']}/{c['losses']}")


def acc(rows):
    return statistics.fmean(p['value'] for p in S.pooled(rows, METRIC).values()) if rows else float('nan')


def keep(rows, tasks):
    return [r for r in rows if r['task'] in tasks]


def mini(arm, tasks, base='none', session=None):
    """The arm against `base` in its mini session, on `tasks`, over the task runs both scored."""
    s = session or MINI[arm]
    a, b = keep(R.load(LITE_BENCH, s, arm), tasks), keep(R.load(LITE_BENCH, s, base), tasks)
    cells = S.common_cells([a, b], METRIC)
    a, b = S.on_cells(a, cells), S.on_cells(b, cells)
    return {'session': s, 'tasks': len({t for t, _ in cells}), 'resolved': acc(a), 'task_runs': len(cells),
            'vs': pick(S.paired(b, a, METRIC)) if arm != base else None}


def uptake(session):
    out = collections.defaultdict(lambda: collections.defaultdict(lambda: [0, set()]))
    for f in glob.glob(str(Path(R.RESULTS)/BENCH/session/'traces/_gateway/*/gateway-*.jsonl*')):
        arm = os.path.basename(f).split('gateway-', 1)[1].split('.jsonl')[0]
        for line in open(f):
            e = json.loads(line)
            c = out[arm][e['tool']]
            c[0] += 1
            c[1].add(e['task'])
    return {a: {t: (c[0], len(c[1])) for t, c in tools.items()} for a, tools in out.items()}


def on_set(on, tasks):
    sub = {a: keep(on[a], tasks) for a in ARMS}
    return {'tasks': len({r['task'] for r in sub['none']}), 'task_runs': len(sub['none']),
            'resolved': {a: acc(sub[a]) for a in ARMS},
            'vs_none': {a: pick(S.paired(sub['none'], sub[a], METRIC)) for a in ARMS[1:]},
            'contrasts': {label: pick(S.paired(sub[b], sub[a], METRIC)) for b, a, label, _ in CONTRASTS}}


def report(session, out=print):
    rows = {a: R.load(BENCH, session, a) for a in ARMS}
    cells = S.common_cells(rows.values(), METRIC)
    on = {a: S.on_cells(rs, cells) for a, rs in rows.items()}
    use = uptake(session)
    res = {'session': session, 'task_runs': len(cells), 'tasks': len({t for t, _ in cells}), 'arms': {},
           'sets': {}, 'subsets': {}, 'mini': {}}
    for name, tasks in SETS.items():
        res['sets'][name] = on_set(on, tasks)
    for name, tasks in MINI_SETS.items():
        res['mini'][name] = {a: mini(a, tasks) for a in ARMS}
        res['mini'][name]['goal − no goal (notes)'] = mini('ampup-goal-notes', tasks, 'ampup-nogoal-notes',
                                                           '2026-10-21-swe-split')
    head, m67, m99 = list(SETS)[0], list(MINI_SETS)[0], list(MINI_SETS)[1]
    h = res['sets'][head]
    out(f"Scored: {len(cells)} of {357 * 2} task runs ({res['tasks']} tasks) by every arm. "
        f"Headline: the {h['tasks']} targets with no same-PR historical task ({h['task_runs']} task runs).\n")
    out('| Arm | Resolved | vs `none` [95% CI] | won/lost | p | Failed (infra) | Cost per task run | '
        '`get_advice` calls (tasks) | Mini, Lite 67: resolved, vs its `none` | Mini, Lite 99 (with the overlap) |')
    out('|---|---|---|---|---|---|---|---|---|---|')
    for a in ARMS:
        scored = [r for r in rows[a] if not infra.failed(r)]
        costs = [r['cost_usd'] for r in scored if r.get('cost_usd') is not None]
        c = h['vs_none'].get(a)
        adv = use.get(a, {}).get('get_advice')
        res['arms'][a] = {'rows': len(rows[a]), 'scored': len(scored), 'failed': len(rows[a]) - len(scored),
                          'cost_per_task_run': statistics.fmean(costs) if costs else None,
                          'cost_total': sum(costs), 'cost_rows': len(costs), 'uptake': use.get(a)}
        d, wl = fmt(c)
        a67, a99 = res['mini'][m67][a], res['mini'][m99][a]
        mcol = lambda m: f"{100 * m['resolved']:.1f}%" + (f", {fmt(m['vs'])[0]}" if m['vs'] else '')
        pv = f"{c['p']:.2f}" if c else '–'
        out(f"| `{a}` | {100 * h['resolved'][a]:.1f}% | {d} | {wl} | {pv} | "
            f"{len(rows[a]) - len(scored)} | {f'${statistics.fmean(costs):.4f}' if costs else '–'} | "
            f"{f'{adv[0]} ({adv[1]})' if adv else '–'} | {mcol(a67)} | {mcol(a99)} |")
    out(f'\n| Contrast, on the {h["tasks"]} | Difference [95% CI] | won/lost | p | Mini, Lite 67 | Mini, Lite 99 |')
    out('|---|---|---|---|---|---|')
    for b, a, label, ms in CONTRASTS:
        c = h['contrasts'][label]
        m = [res['mini'][k]['goal − no goal (notes)']['vs'] if ms else None for k in (m67, m99)]
        d, wl = fmt(c)
        out(f"| {label} | {d} | {wl} | {c['p']:.2f} | "
            + ' | '.join(fmt(x)[0] if x else 'different sessions' for x in m) + ' |')
    out('\n| Targets | ' + ' | '.join(f'`{a}`' for a in ARMS) + ' | goal − no goal |')
    out('|---|' + '---|' * (len(ARMS) + 1))
    for name, s in res['sets'].items():
        cols = [f"{100 * s['resolved']['none']:.1f}%"] + \
               [f"{100 * s['resolved'][a]:.1f}% ({fmt(s['vs_none'][a])[0]})" for a in ARMS[1:]]
        out(f"| {name}: {s['tasks']} tasks | " + ' | '.join(cols) + f" | {fmt(s['contrasts'][CONTRASTS[0][2]])[0]} |")
    out(f'\n| Subset of the {h["tasks"]} | ' + ' | '.join(f'`{a}`' for a in ARMS) + ' | goal − no goal |')
    out('|---|' + '---|' * (len(ARMS) + 1))
    for name, tasks in SUBSETS.items():
        s = on_set(on, tasks & CLEAN)
        res['subsets'][name] = s
        cols = [f"{100 * s['resolved']['none']:.1f}%"] + \
               [f"{100 * s['resolved'][a]:.1f}% ({fmt(s['vs_none'][a])[0]})" for a in ARMS[1:]]
        out(f"| {name}: {s['tasks']} tasks | " + ' | '.join(cols) + f" | {fmt(s['contrasts'][CONTRASTS[0][2]])[0]} |")
    out('\n| Arm | Tasks with both runs | Same outcome both runs | Resolved run 0 / run 1 |')
    out('|---|---|---|---|')
    for a in ARMS:
        by = collections.defaultdict(dict)
        for r in on[a]:
            by[r['task']][r['run']] = S.value(r, METRIC)
        both = {t: v for t, v in by.items() if len(v) == 2}
        same = sum(v[0] == v[1] for v in both.values())
        res['arms'][a]['agreement'] = {'tasks': len(both), 'same': same}
        out(f"| `{a}` | {len(both)} | {same} ({100 * same / max(1, len(both)):.1f}%) | "
            f"{sum(v[0] for v in both.values()):.0f} / {sum(v[1] for v in both.values()):.0f} |")
    fails = collections.Counter()
    for a in ARMS:
        for r in rows[a]:
            if infra.failed(r):
                fails[(a, r['task'], (r.get('error') or '')[:90])] += 1
    res['failures'] = [{'arm': a, 'task': t, 'error': e, 'rows': n} for (a, t, e), n in sorted(fails.items())]
    if fails:
        out('\n| Arm | Task | Infrastructure failure (left out of every arm) | Rows |')
        out('|---|---|---|---|')
        for (a, t, e), n in sorted(fails.items()):
            out(f'| `{a}` | {t} | {e} | {n} |')
    return res


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('session')
    p.add_argument('--json')
    a = p.parse_args()
    res = report(a.session)
    if a.json:
        Path(a.json).write_text(json.dumps(res, indent=1, default=list) + '\n')


if __name__ == '__main__':
    main()
