"""Repeat corrections: a person tells their agent a standing rule that a teammate already told theirs.

Arm-blind and deterministic, with no model call of its own. The engine's request grader (v5 and later) gives a
request a `rule` where it sets one for the person's future work: a correction that holds beyond its task ("production
is read-only", "use the deploy script") or an "always / never / from now on" instruction, worded as one short
instruction. The grader does not see the arm. Each such rule is one rule told. It is a repeat when a different person
told a matching rule earlier, in any session of any arm since the data begins. Two rules match when the cosine of
their TF-IDF vectors over content words (as the engine's share check reads words: four letters or more but the
commonest, numbers, short tool names; a plural's s dropped; IDF over all rules) is at least THRESHOLD.

A rule told as a correction (its request is the next message of a request graded `corrected`) is counted apart too.
Outputs carry counts only, never rule text; `pairs` prints matched pairs for the hand check PLAN.md asks for.
"""
import collections, json, math, os, re, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from paths import CONV

THRESHOLD = 0.4
# A repeat a served team note could have prevented: at least this many other people told the rule earlier (a rule
# reaches the team only once share_people / advice_learn_people people set it, 2 or more).
PREVENTABLE = 2
MIN_GRADER = 5
COMMON = set('this that these those with from into here there they them their have been were will would should when '
             'what which about only every always never make sure dont before after first then just also your user '
             'agent instead unless asked asks without'.split())
SHORT = set('uv gh pr ci cd db ui ux qa vm k8s npm pnpm git sql api cli mcp env aws gcp llm sdk ssh pip tsc '
            'jest vite'.split())


def words(text):
    out = []
    for w in re.split(r'[^0-9a-z]+', text.lower()):
        if not w: continue
        if any(c.isdigit() for c in w) or (len(w) >= 4 and w not in COMMON) or w in SHORT:
            if w.endswith('s') and len(w) > 4 and not w.endswith('ss'): w = w[:-1]
            out.append(w)
    return out


def told(conv):
    """The rules one conversation's graded requests set, in order: (offset, rule, told as a correction)."""
    s = (conv or {}).get('session') or {}
    t = (s.get('verdicts') or {}).get('tasks') or {}
    if (t.get('v') or 0) < MIN_GRADER: return None
    graded = t.get('graded') or []
    corrected_to = {g.get('to') for g in graded if g.get('grade') == 'corrected'}
    return [(g.get('at'), g['rule'], g.get('at') in corrected_to) for g in graded if isinstance(g.get('rule'), str) and g['rule'].strip()]


def _items(rows):
    items, per = [], {}
    for r in rows:
        p = os.path.join(CONV, f'{r["id"]}.json')
        rules = told(json.load(open(p))) if os.path.exists(p) else None
        per[r['id']] = dict(rules_graded=rules is not None, rules=0, correction_rules=0, repeats=0, correction_repeats=0, preventable_repeats=0)
        for at, rule, corr in rules or []:
            per[r['id']]['rules'] += 1; per[r['id']]['correction_rules'] += corr
            items.append(((r['asked'], at or 0, r['id']), r['user'], r['id'], rule, corr, words(rule)))
    items.sort(key=lambda x: x[0])
    return items, per


def _vectors(items):
    df = collections.Counter(w for *_, wd in items for w in set(wd)); n = len(items); vec = []
    for *_, wd in items:
        tf = collections.Counter(wd)
        v = {w: (1 + math.log(c)) * math.log((1 + n) / (1 + df[w])) for w, c in tf.items()}
        z = math.sqrt(sum(x * x for x in v.values())) or 1.0
        vec.append({w: x / z for w, x in v.items()})
    return vec


def _matches(items, vec, lo, hi=9.0):
    """(i, j, cosine): j told earlier than i by a different person, lo <= cosine < hi."""
    index = collections.defaultdict(list)
    for j, v in enumerate(vec):
        for w in v: index[w].append(j)
    for i, v in enumerate(vec):
        dots = collections.Counter()
        for w, x in v.items():
            for j in index[w]:
                if j < i: dots[j] += x * vec[j][w]
        for j, c in dots.items():
            if lo <= c < hi and items[j][1] != items[i][1] and items[j][0][:1] < items[i][0][:1]:
                yield i, j, c


def find(rows):
    """Per session id: rules told and repeats (and those told as corrections). Rows: the people whose rules count."""
    items, per = _items(rows)
    vec = _vectors(items)
    tellers = collections.defaultdict(set)
    for i, j, _ in _matches(items, vec, THRESHOLD): tellers[i].add(items[j][1])
    rep = set(tellers); prev = {i for i, t in tellers.items() if len(t) >= PREVENTABLE}
    for i in rep:
        per[items[i][2]]['repeats'] += 1; per[items[i][2]]['correction_repeats'] += items[i][4]
        per[items[i][2]]['preventable_repeats'] += i in prev
    return per, dict(rules=len(items), repeats=len(rep), correction_rules=sum(x[4] for x in items),
                     correction_repeats=sum(items[i][4] for i in rep), preventable_repeats=len(prev), sessions_graded_v5=sum(p['rules_graded'] for p in per.values()),
                     threshold=THRESHOLD, min_grader=MIN_GRADER)


def pairs(rows, k=40, lo=THRESHOLD, hi=9.0, seed=0):
    """For the hand check of precision (printed locally, never written to the outputs): k random matched pairs."""
    import random
    items, _ = _items(rows)
    found = [(round(c, 2), items[j][3], items[i][3]) for i, j, c in _matches(items, _vectors(items), lo, hi)]
    random.Random(seed).shuffle(found)
    return found[:k], len(found)


if __name__ == '__main__':
    from paths import data
    from build_table import population
    P = population(json.load(open(data('sessions_table.json'))))
    lo = float(sys.argv[1]) if len(sys.argv) > 1 else THRESHOLD; hi = float(sys.argv[2]) if len(sys.argv) > 2 else 9.0
    ps, n = pairs(P, k=int(sys.argv[3]) if len(sys.argv) > 3 else 30, lo=lo, hi=hi)
    print(f'{n} matched pairs with cosine in [{lo}, {hi}); a sample:')
    for c, a, b in ps: print(f'-- {c}\n   earlier: {a}\n   later:   {b}')
