"""Weekly readout of the forward holdout test of AmpUp Memory on one org (PLAN.md; org ampup).

    HOLDOUT_READOUT_DIR=<data folder> python3 readout.py [--since YYYY-MM-DD] [--until YYYY-MM-DD] [--offline] [--all-withheld]

Headline (PLAN.md amendment of 2026-12-17, second): human interventions per session, then the repeat-correction rate
(repeats.py); the verdict line applies the kill criterion to the headline at the planned end (TEST_DAYS after
--since) and says INTERIM before it.

Downloads /admin activity and conversations incrementally (read-only ops only), rebuilds data/sessions_table.json,
and writes out/readout-<date>.json and .md. Intention to treat by assigned arm; no LLM calls; the outputs hold
counts and rates only, people as P1, P2... (labels kept in data/people_labels.json).

--all-withheld (PLAN.md third amendment): only sessions whose arm record says the holdout withholds all memory
(`arm_version` >= 2, in both arms), and the window starts on the day of the first such holdout session, later than
--since where both are given: the test window (TEST_DAYS, the verdict, A8) restarts there. A session without the field
after that day was drawn by a server from before the change (old and new servers overlap while it rolls out): dropped
and counted. A marked holdout session that memory pushed something into anyway (a note served, a recall, a team-shared
note) is dropped as contaminated (A9, extended).
"""
import argparse, collections, concurrent.futures as cf, datetime as dt, glob, json, os, random, re, statistics as st, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import numpy as np
from paths import ROOT, DATA, CONV, OUT, data
import admin
import analyze
import newfields
import repeats
from build_table import build_rows, population, excluded_accounts, PEOPLE_H, RESTATE, AUTO_CONT, SUMMARY_WORDS

BASELINE = data('baseline-2026-12-16')
SINCE_SECS = 86400 * 365
MARGIN_US = 3600 * 10**6
MIN_HOLDOUT_GRADED = 20
KNOWN_ARMS = {'advice', 'trial', 'holdout'}
PRIMARY = 'correction_share_of_graded_requests'  # A1's primary; secondary since the 2026-12-17 amendment
HEADLINE = 'interventions_per_session'
REPEATS = 'repeat_corrections_per_100_sessions'  # the headline until the second 2026-12-17 amendment
KILL_REL_DROP = 0.25  # PLAN.md 2026-12-17: under a 25% relative drop, or a 95% interval that includes 0, no headline
TEST_DAYS = 42        # planned duration: 6 weeks from --since
MIN_GRADER = 5        # A8
ALL_WITHHELD = 2      # PLAN.md third amendment: the engine's ARM_VERSION from which the holdout withholds all memory
SECONDARY = ['failed_by_requests', 'sessions_with_any_correction', 'pr_merged_given_pr_created', 'sessions_opening_a_pr']
LABELS = {PRIMARY: 'Correction share of graded requests (A1 primary; secondary since 2026-12-17)', 'failed_by_requests': 'Sessions failed by requests',
          'sessions_with_any_correction': 'Sessions with any correction', 'pr_merged_given_pr_created': 'PRs merged, given opened',
          'sessions_opening_a_pr': 'Sessions opening a PR', 'judge_succeeded': 'Judge: succeeded (diagnostic)',
          'judge_failed': 'Judge: failed (diagnostic)', 'tool_errors_per_call': 'Tool errors per call',
          'routed': 'Sessions routed a team note', 'reexplain_proxy': 'First message restates prior context (proxy)'}


def atomic_json(obj, path, **kw):
    tmp = path + '.tmp'
    with open(tmp, 'w') as f: json.dump(obj, f, **kw)
    os.replace(tmp, path)


# ---------------------------------------------------------------- download (incremental, read-only) -----------
def fetch_activity():
    path = data('activity_entries.json')
    old = json.load(open(path)) if os.path.exists(path) else []
    stop_at = (max(e['updated_at'] for e in old) - MARGIN_US) if old else None
    fresh, after, pages, summary, t0 = [], '9999999999999999:', 0, None, time.time()
    while True:
        r = admin.admin({'op': 'activity', 'limit': 500, 'since_secs': SINCE_SECS, 'after': after}, timeout=600)
        pages += 1
        if pages == 1: summary = {k: v for k, v in r.items() if k != 'entries'}
        fresh += r['entries']
        print(f'  activity page {pages}: {len(r["entries"])} entries', flush=True)
        if stop_at and r['entries'] and r['entries'][-1]['updated_at'] < stop_at: break
        if not r.get('more') or not r.get('next') or not r['entries']: break
        after = r['next']
    old_by = {e['id']: e for e in old}
    fresh_ids = {e['id'] for e in fresh}
    merged = fresh + [e for e in old if e['id'] not in fresh_ids]
    log = dict(pages=pages, seconds=round(time.time() - t0, 1), returned=len(fresh),
               new=sum(1 for e in fresh if e['id'] not in old_by),
               changed=sum(1 for e in fresh if e['id'] in old_by and old_by[e['id']]['updated_at'] != e['updated_at']),
               kept_local_only=len(merged) - len(fresh), total=len(merged))
    atomic_json(merged, path)
    atomic_json(summary, data('activity_summary.json'), indent=1)
    return merged, log


def conv_needs(e):
    p = os.path.join(CONV, f'{e["id"]}.json')
    if not os.path.exists(p): return 'new'
    c = json.load(open(p)); cs, es = c.get('session') or {}, e['session']
    if e['updated_at'] > c.get('updated_at', 0): return 'changed'
    differs = (json.dumps(cs.get('verdicts'), sort_keys=True) != json.dumps(es.get('verdicts'), sort_keys=True)
               or cs.get('prs') != es.get('prs') or cs.get('ended_at') != es.get('ended_at'))
    return 'changed' if differs and e['updated_at'] >= c.get('updated_at', 0) else None


def fetch_convs(E):
    todo = []
    for e in E:
        if e['kind'] == 'session' and e['session']['harness'] in PEOPLE_H and e['session'].get('ended_at'):
            why = conv_needs(e)
            if why: todo.append((e['id'], why))
    def get(i):
        err = None
        for a in range(4):
            try:
                atomic_json(admin.admin({'op': 'conversation', 'id': i}, timeout=180), os.path.join(CONV, f'{i}.json'))
                return 1
            except Exception as ex:  # retried; a session still failing is counted and reported, not fatal
                err = ex; time.sleep(2 + 3 * a)
        print('  FAIL', i[:8], type(err).__name__, flush=True)
        return 0
    t0 = time.time()
    with cf.ThreadPoolExecutor(8) as ex:
        ok = list(ex.map(get, [i for i, _ in todo]))
    c = collections.Counter(w for _, w in todo)
    return dict(new=c['new'], changed=c['changed'], fetched=sum(ok), failed=len(todo) - sum(ok), seconds=round(time.time() - t0, 1))


# ---------------------------------------------------------------- labels -------------------------------------
def people_labels(rows):
    path = data('people_labels.json')
    lab = json.load(open(path)) if os.path.exists(path) else {}
    first = {}
    for r in rows: first[r['user']] = min(first.get(r['user'], r['asked']), r['asked'])
    for u in sorted(first, key=lambda u: (first[u], u)):
        if u not in lab: lab[u] = f'P{len(lab) + 1}'
    atomic_json(lab, path, indent=1)
    return lab


# ---------------------------------------------------------------- metrics ------------------------------------
def ratio_metric(rows, f, val, B=10000):
    d = analyze.by_person(rows, f, val); us = list(d)
    a, na = analyze.ratio(d, us, 'advice'); h, nh = analyze.ratio(d, us, 'holdout')
    lo, hi = analyze.boot(d, B=B) if na and nh else (float('nan'), float('nan'))
    return dict(advice=a, holdout=h, n_advice=na, n_holdout=nh, diff=a - h, ci=[lo, hi])


def ratio_rel(rows, f, val, B=10000, seed=0):
    """Ratio of sums by arm, the difference (served - withheld) and the relative drop 1 - served/withheld, each with
    a 95% person-cluster bootstrap interval over the same resamples (B, seed 0, as analyze.boot)."""
    d = analyze.by_person(rows, f, val); us = list(d)
    a, na = analyze.ratio(d, us, 'advice'); h, nh = analyze.ratio(d, us, 'holdout')
    out = dict(advice=a, holdout=h, n_advice=na, n_holdout=nh, diff=a - h, ci=[float('nan')] * 2,
               rel_drop=(1 - a / h) if h == h and h > 0 else float('nan'), rel_ci=[float('nan')] * 2)
    if not (na and nh and us): return out
    rng = random.Random(seed); diffs, rels = [], []
    for _ in range(B):
        smp = [rng.choice(us) for _ in us]
        x, _ = analyze.ratio(d, smp, 'advice'); y, _ = analyze.ratio(d, smp, 'holdout')
        if x == x and y == y:
            diffs.append(x - y)
            if y > 0: rels.append(1 - x / y)
    q = lambda v: [sorted(v)[int(.025 * len(v))], sorted(v)[int(.975 * len(v))]] if v else [float('nan')] * 2
    out['ci'] = q(diffs); out['rel_ci'] = q(rels); out['rel_resamples'] = len(rels)
    return out


def verdict(m, args, last_day):
    """The kill criterion on the headline: three states, and INTERIM before the planned end. "Its interval includes 0"
    is read on the difference's interval, which keeps every resample; the relative drop's own interval drops the
    resamples whose withheld arm has no repeat, so it is reported (with how many it kept) but not decided on."""
    rel, (lo, hi) = m['rel_drop'], m['ci']
    if not args.since:
        return 'NOT EVALUABLE: no --since, so this is not the test window.'
    end = dt.date.fromisoformat(args.since) + dt.timedelta(days=TEST_DAYS - 1)
    seen = dt.date.fromisoformat(args.until or last_day) if (args.until or last_day) else dt.date.fromisoformat(args.since)
    if rel != rel or lo != lo or not m['n_holdout']:
        state = 'NOT EVALUABLE: no interventions in the withheld arm yet (or no data in one arm).'
    elif rel >= KILL_REL_DROP and hi < 0:
        state = f'HEADLINE: relative drop {100 * rel:.0f}% >= {100 * KILL_REL_DROP:.0f}% and the 95% interval of the difference [{lo:+.2f}, {hi:+.2f}] excludes 0.'
    else:
        why = [] if rel >= KILL_REL_DROP else [f'relative drop {100 * rel:.0f}% is under {100 * KILL_REL_DROP:.0f}%']
        if hi >= 0: why.append(f'the 95% interval of the difference [{lo:+.2f}, {hi:+.2f}] includes 0')
        state = 'KILL (do not headline): ' + ' and '.join(why) + '.'
    if seen < end:
        day = (seen - dt.date.fromisoformat(args.since)).days + 1
        return f'INTERIM, day {day} of {TEST_DAYS} (planned end {end}): not a verdict. On the data so far: {state}'
    return f'FINAL (window ended {end}): {state}'


def safe_medboot(rows, key):
    n = {a: sum(1 for r in rows if r['_arm'] == a and r[key] is not None) for a in ('advice', 'holdout')}
    if n['advice'] and n['holdout']: return analyze.medboot(rows, key)
    nan = float('nan')
    med = {a: (st.median([r[key] for r in rows if r['_arm'] == a and r[key] is not None]) if n[a] else nan) for a in n}
    return med['advice'], n['advice'], med['holdout'], n['holdout'], nan, nan


def primary_of(rows):
    f, val = analyze.M[PRIMARY]
    return ratio_metric(rows, f, val)


HARNESS_WITH_TURNS = 'the share of sessions whose transcript carries the person\'s messages (Codex\'s are condensed and carry none)'


def headline(itt, rows, args, last_day):
    """The headline, human interventions per session, and the repeat-correction rate (repeats.py), by arm."""
    per, totals = repeats.find(population(rows))  # all history, both arms: whether a teammate told it before
    for r in itt:
        x = per.get(r['id']) or {}
        r['_rules_graded'] = bool(x.get('rules_graded')); r['_rep'] = x.get('repeats', 0); r['_crep'] = x.get('correction_repeats', 0)
        r['_prep'] = x.get('preventable_repeats', 0)
        r['_rules'] = x.get('rules', 0)
        r['_interventions'] = r['corrected'] + r.get('interrupts', 0) + r.get('mid_turn', 0)
    g = lambda r: r['_rules_graded']
    H = dict(totals_all_history=totals)
    H[REPEATS] = ratio_rel(itt, g, lambda r: (100 * r['_rep'], 1))
    H['repeat_corrections_told_as_corrections_per_100_sessions'] = ratio_rel(itt, g, lambda r: (100 * r['_crep'], 1))
    H['preventable_repeats_per_100_sessions'] = ratio_rel(itt, g, lambda r: (100 * r['_prep'], 1))
    H['rules_told_per_100_sessions'] = ratio_rel(itt, g, lambda r: (100 * r['_rules'], 1))
    H['share_of_rules_that_repeat'] = ratio_rel(itt, lambda r: r['_rules_graded'] and r['_rules'] > 0, lambda r: (r['_rep'], r['_rules']))
    H['sessions_graded_v5'] = arm_counts(itt, g); H['sessions'] = arm_counts(itt, lambda r: True)
    H['repeats_in_window'] = {a: sum(r['_rep'] for r in itt if r['_arm'] == a) for a in ('advice', 'holdout')}
    H[HEADLINE] = ratio_rel(itt, lambda r: True, lambda r: (r['_interventions'], 1))
    H['verdict'] = verdict(H[HEADLINE], args, last_day)
    H['interventions_components'] = {k: {a: sum(r.get(f, 0) for r in itt if r['_arm'] == a) for a in ('advice', 'holdout')}
                                     for k, f in (('corrected_requests', 'corrected'), ('interrupts', 'interrupts'), ('mid_turn_messages', 'mid_turn'))}
    by_h = collections.defaultdict(lambda: [0, 0])
    for r in itt: by_h[r['harness']][0] += 1; by_h[r['harness']][1] += r['user_turns'] > 0
    H['interrupt_coverage_by_harness'] = dict(note=HARNESS_WITH_TURNS, harnesses={h: dict(sessions=v[0], with_person_messages=v[1]) for h, v in sorted(by_h.items())})
    return H


def block(rows, label):
    """Primary, secondary and median cost/turns (priced sessions, with coverage) by arm."""
    out = dict(label=label, n_sessions={a: sum(1 for r in rows if r['_arm'] == a) for a in ('advice', 'holdout')},
               people=len({r['user'] for r in rows if r['_arm']}), metrics={}, medians={})
    for k in [PRIMARY] + SECONDARY + ['judge_succeeded', 'judge_failed', 'tool_errors_per_call']:
        f, val = analyze.M[k]; out['metrics'][k] = ratio_metric(rows, f, val)
    priced = [r for r in rows if r['priced']]
    for k, key in (('cost_usd', 'cost'), ('turns', 'turns'), ('tokens', 'tokens')):
        ma, na, mh, nh, lo, hi = safe_medboot(priced, key)
        out['medians'][k] = dict(advice=ma, holdout=mh, n_advice=na, n_holdout=nh, diff=ma - mh, ci=[lo, hi])
    out['priced_coverage'] = {a: dict(priced=sum(1 for r in priced if r['_arm'] == a), sessions=out['n_sessions'][a])
                              for a in ('advice', 'holdout')}
    return out


def cs(rows):
    c = sum(r['corrected'] for r in rows); g = sum(r['accepted'] + r['corrected'] for r in rows)
    return c / g if g else None


def per_person(rows, lab):
    users = sorted({r['user'] for r in rows}, key=lambda u: int(lab[u][1:]))
    table, diffs = [], []
    for u in users:
        a = [r for r in rows if r['user'] == u and r['_arm'] == 'advice']; h = [r for r in rows if r['user'] == u and r['_arm'] == 'holdout']
        ga = sum(r['accepted'] + r['corrected'] for r in a); gh = sum(r['accepted'] + r['corrected'] for r in h)
        n = len(a) + len(h)
        row = dict(person=lab[u], sessions_advice=len(a), sessions_holdout=len(h), holdout_share=len(h) / n if n else None,
                   graded_advice=ga, graded_holdout=gh, cs_advice=cs(a), cs_holdout=cs(h),
                   counted=gh >= MIN_HOLDOUT_GRADED and cs(a) is not None)
        row['diff'] = row['cs_advice'] - row['cs_holdout'] if row['cs_advice'] is not None and row['cs_holdout'] is not None else None
        if row['counted']: diffs.append(row['diff'])
        table.append(row)
    eq = dict(min_holdout_graded=MIN_HOLDOUT_GRADED, people_counted=len(diffs), lower=sum(d < 0 for d in diffs),
              higher=sum(d > 0 for d in diffs), equal=sum(d == 0 for d in diffs))
    if diffs:
        rng = random.Random(0); bs = sorted(st.mean([rng.choice(diffs) for _ in diffs]) for _ in range(10000))
        eq.update(mean=st.mean(diffs), median=st.median(diffs), mean_ci=[bs[250], bs[9750]])
    return table, eq


# ---------------------------------------------------------------- power (model of robust_power.py, vectorised) --
def power(G, per_day, share, eff, n_days, B=5000, boot=200, seed=1):
    """Share of simulated forward tests at `share` holdout whose 97.5% person-cluster bootstrap bound is below 0.

    As robust_power.py: resample graded sessions; in the advice arm each corrected request is removed with
    probability `eff` (and leaves the graded count); ratio-of-sums difference; person-cluster bootstrap.
    """
    rng = np.random.default_rng(seed)
    users = sorted({r['user'] for r in G}); uix = {u: i for i, u in enumerate(users)}
    U = np.array([uix[r['user']] for r in G]); C = np.array([r['corrected'] for r in G]); A = np.array([r['accepted'] for r in G])
    n = int(per_day * n_days); hits = 0
    if n < 2: return 0.0
    for _ in range(B):
        idx = rng.integers(0, len(G), n); hold = rng.random(n) < share
        c = C[idx].copy(); c[~hold] = rng.binomial(c[~hold], 1 - eff); g = A[idx] + c
        S = np.zeros((len(users), 4))
        np.add.at(S, (U[idx], 0), np.where(~hold, c, 0)); np.add.at(S, (U[idx], 1), np.where(~hold, g, 0))
        np.add.at(S, (U[idx], 2), np.where(hold, c, 0)); np.add.at(S, (U[idx], 3), np.where(hold, g, 0))
        present = np.where(S.sum(1) > 0)[0]; S = S[present]; k = len(present)
        W = rng.multinomial(k, np.full(k, 1 / k), size=boot); T = W @ S
        with np.errstate(invalid='ignore', divide='ignore'):
            d = np.where(T[:, 1] > 0, T[:, 0] / T[:, 1], 0) - np.where(T[:, 3] > 0, T[:, 2] / T[:, 3], 0)
        if np.sort(d)[int(.975 * boot)] < 0: hits += 1
    return hits / B


def power_headline(G, per_day, share, eff, n_days, B=2000, boot=200, seed=1):
    """Share of simulated tests that pass the kill criterion: relative drop >= KILL_REL_DROP and the 97.5% bound of
    the person-cluster bootstrap difference below 0. G: (person, repeats) per session; in the served arm each repeat
    is removed with probability `eff` (the true relative drop); sessions drawn with replacement, `per_day` a day."""
    rng = np.random.default_rng(seed)
    users = sorted({u for u, _ in G}); uix = {u: i for i, u in enumerate(users)}
    U = np.array([uix[u] for u, _ in G]); C = np.array([c for _, c in G])
    n = int(per_day * n_days); hits = 0
    if n < 2 or not C.any(): return 0.0
    for _ in range(B):
        idx = rng.integers(0, len(G), n); hold = rng.random(n) < share
        c = C[idx].copy(); c[~hold] = rng.binomial(c[~hold], 1 - eff)
        S = np.zeros((len(users), 4))
        np.add.at(S, (U[idx], 0), np.where(~hold, c, 0)); np.add.at(S, (U[idx], 1), (~hold).astype(float))
        np.add.at(S, (U[idx], 2), np.where(hold, c, 0)); np.add.at(S, (U[idx], 3), hold.astype(float))
        T0 = S.sum(0)
        if T0[1] == 0 or T0[3] == 0 or T0[2] == 0: continue
        if 1 - (T0[0] / T0[1]) / (T0[2] / T0[3]) < KILL_REL_DROP: continue
        present = np.where(S.sum(1) > 0)[0]; S = S[present]; k = len(present)
        W = rng.multinomial(k, np.full(k, 1 / k), size=boot); T = W @ S
        with np.errstate(invalid='ignore', divide='ignore'):
            d = np.where(T[:, 1] > 0, T[:, 0] / T[:, 1], 0) - np.where(T[:, 3] > 0, T[:, 2] / T[:, 3], 0)
        if np.sort(d)[int(.975 * boot)] < 0: hits += 1
    return hits / B


def weeks_to_power(G, per_day, share, eff=0.25, target=0.8, max_weeks=104):
    lo, hi = 1, max_weeks
    if power(G, per_day, share, eff, 7 * hi) < target: return None, {}
    seen = {}
    while lo < hi:
        mid = (lo + hi) // 2; p = seen.setdefault(mid, power(G, per_day, share, eff, 7 * mid))
        if p >= target: hi = mid
        else: lo = mid + 1
    return lo, {str(k): v for k, v in sorted(seen.items())}


# ---------------------------------------------------------------- the readout --------------------------------
def in_window(r, since, until):
    return (not since or r['day'] >= since) and (not until or r['day'] <= until)


def all_withheld_start(rows):
    """The day of the first person session in the holdout arm whose arm record says all memory is withheld."""
    return min((r['day'] for r in population(rows) if r['arm'] == 'holdout' and (r.get('arm_version') or 0) >= ALL_WITHHELD),
               default=None)


def readout(rows, E, lab, args, fetch_log):
    marked = lambda r: (r.get('arm_version') or 0) >= ALL_WITHHELD
    unmarked_after = 0
    if args.all_withheld:
        start = all_withheld_start(rows)
        if start is None:
            sys.exit('--all-withheld: no holdout session yet records that all memory is withheld (arm_version 2)')
        args.since_given, args.since = args.since, max(start, args.since or start)
        unmarked_after = sum(1 for r in population(rows) if in_window(r, args.since, args.until) and not marked(r))
    P = [dict(r, _arm=analyze.arm(r, True)) for r in population(rows) if in_window(r, args.since, args.until)
         and (marked(r) or not args.all_withheld)]
    other_arms = collections.Counter(r['arm'] for r in P if r['arm'] not in KNOWN_ARMS)
    R = dict(generated=dt.datetime.now().isoformat(timespec='seconds'), offline=args.offline,
             window=dict(since=args.since, until=args.until, first_day=min((r['day'] for r in P), default=None),
                         last_day=max((r['day'] for r in P), default=None)),
             fetch=fetch_log,
             population=dict(person_sessions=len(P), people=len({r['user'] for r in P}),
                             by_arm=dict(collections.Counter(r['arm'] for r in P)),
                             other_arm_values_excluded=dict(other_arms),
                             excluded_note='program prompts, the shared account and sessions with no person turn are excluded'))
    # A8: in the test window, only sessions graded by grader v5 or later (an ungraded session stays: it has no grades).
    old_grader = {r['id'] for r in P if args.since and r.get('grader_v') is not None and r['grader_v'] < MIN_GRADER}
    P = [r for r in P if r['id'] not in old_grader]
    # A9: a holdout session that was handed a team-shared note anyway is contaminated and dropped (counted here). It
    # sees only leaks the engine records (lookup outcome team_shared); unrecorded paths are listed in PLAN.md.
    # Extended for --all-withheld: a marked holdout session memory pushed anything into (a note served, its own too, a
    # recall, a team-shared note), as the engine records it.
    contaminated = {r['id'] for r in P if r['_arm'] == 'holdout' and ((r['ts_served'] or 0) > 0
                                                                       or (args.all_withheld and r.get('pushed', 0) > 0))}
    itt = [r for r in P if r['_arm'] and r['id'] not in contaminated]
    R['population']['dropped_grader_before_v5'] = len(old_grader)
    R['population']['dropped_contaminated_holdout'] = len(contaminated)
    R['population']['all_withheld'] = dict(on=bool(args.all_withheld), since_given=getattr(args, 'since_given', args.since),
                                           window_start=args.since if args.all_withheld else None,
                                           dropped_unmarked=unmarked_after)
    R['population']['excluded_accounts'] = len(excluded_accounts())
    print('  headline', flush=True)
    R['headline'] = headline(itt, rows, args, R['window']['last_day'])
    print('  ITT block', flush=True)
    R['itt'] = block(itt, 'all person sessions by assigned arm (ITT), trial pooled with advice')
    R['itt_trial_excluded_primary'] = primary_of([dict(r, _arm=analyze.arm(r, False)) for r in P if analyze.arm(r, False)])
    table, eq = per_person(itt, lab)
    R['per_person'] = table; R['equal_weight'] = eq
    # sensitivity: drop the person with the most holdout graded requests
    hg = collections.Counter()
    for r in itt:
        if r['_arm'] == 'holdout': hg[r['user']] += r['accepted'] + r['corrected']
    if hg:
        top = hg.most_common(1)[0][0]
        R['sensitivity_drop_heaviest_holdout'] = dict(person=lab[top], holdout_graded=hg[top],
                                                       primary=primary_of([r for r in itt if r['user'] != top]))
    # population checks
    wk = collections.defaultdict(lambda: [0, 0, 0])
    for r in itt:
        wk[r['week']][0] += 1; wk[r['week']][1] += r['_arm'] == 'holdout'; wk[r['week']][2] += r['accepted'] + r['corrected'] > 0
    th = collections.defaultdict(set); parts = collections.Counter()
    for r in itt:
        if r['thread']: th[r['thread']].add(r['_arm']); parts[r['thread']] += 1
    mixed = {t for t, a in th.items() if len(a) > 1}
    R['checks'] = dict(
        weekly=[dict(week=w, sessions=v[0], holdout_share=v[1] / v[0], graded_sessions=v[2]) for w, v in sorted(wk.items())],
        threads=dict(multi_part=sum(1 for n in parts.values() if n > 1), crossing_arms=len(mixed),
                     sessions_in_crossing_threads=sum(parts[t] for t in mixed),
                     primary_without_crossing_threads=primary_of([r for r in itt if r['thread'] not in mixed])),
        routed_share=ratio_metric(itt, lambda r: True, lambda r: (int(r['routed']), 1)))
    print('  routed-only block', flush=True)
    R['routed_only_diagnostic'] = block([r for r in itt if r['routed']], 'DIAGNOSTIC: routed sessions only (a team note served, or withheld in the holdout); not randomised')
    # power so far
    G = [r for r in itt if r['accepted'] + r['corrected'] > 0]
    G_all = [r for r in population(rows) if r['accepted'] + r['corrected'] > 0 and r['arm'] in KNOWN_ARMS]
    pool = G if len(G) >= 200 else G_all
    days = len({r['day'] for r in G})
    per_day = len(G) / days if days else 0.0
    share_obs = sum(r['_arm'] == 'holdout' for r in G) / len(G) if G else 0.0
    org_share, org_field = newfields.holdout_share(json.load(open(data('activity_summary.json')))) if os.path.exists(data('activity_summary.json')) else (None, None)
    if org_share is None:
        shares = [r['org_holdout_share'] for r in P if r['org_holdout_share'] is not None]
        if shares: org_share, org_field = shares[0], P[[r['org_holdout_share'] for r in P].index(shares[0])]['org_holdout_share_field']
    elapsed_days = ((dt.date.fromisoformat(args.until or R['window']['last_day']) - dt.date.fromisoformat(args.since)).days + 1) if args.since and P else 0
    pw = dict(graded_sessions_per_day=per_day, graded_days=days, holdout_share_observed=share_obs,
              org_holdout_share_exposed=org_share, org_holdout_share_field=org_field, elapsed_days=elapsed_days,
              resample_pool=('window' if pool is G else 'all history (window under 200 graded sessions)'), pool_sessions=len(pool),
              effect='25% relative drop in corrected requests', target=0.8, sims=5000, bootstrap_per_sim=200, scenarios={})
    print('  power', flush=True)
    for name, share in (('observed_share', share_obs), ('org_share', org_share), ('planned_50pct', 0.5)):
        if share is None or share <= 0 or per_day <= 0: continue
        w, curve = weeks_to_power(pool, per_day, share)
        fixed = {f'{int(e * 100)}pct_{k}w': power(pool, per_day, share, e, 7 * k) for e in (0.25, 0.15) for k in (4, 6)}
        pw['scenarios'][name] = dict(share=share, weeks_total=w, weeks_left=(max(0.0, w - elapsed_days / 7) if w else None),
                                     curve=curve, fixed=fixed)
    R['power'] = pw
    # Power of the headline (interventions per session) against the kill criterion, at the planned 50% holdout.
    interventions = lambda r: r['corrected'] + r.get('interrupts', 0) + r.get('mid_turn', 0)
    hist = [r for r in population(rows) if analyze.arm(r, True) and not (r.get('grader_v') is not None and r['grader_v'] < MIN_GRADER)]
    pool_h = itt if len(itt) >= 300 else hist
    hdays = len({r['day'] for r in pool_h})
    per_day_h = len(pool_h) / hdays if hdays else 0.0
    G = [(r['user'], interventions(r)) for r in pool_h]
    print('  headline power', flush=True)
    R['headline_power'] = dict(
        sessions_per_day=per_day_h, resample_pool=('window' if pool_h is itt else 'all history'), pool_sessions=len(G),
        pool_interventions_per_session=(sum(c for _, c in G) / len(G)) if G else None, share=0.5, sims=2000, bootstrap_per_sim=200,
        criterion=f'relative drop >= {int(100 * KILL_REL_DROP)}% and the 95% interval excludes 0',
        power={f'true_drop_{int(100 * e)}pct_{w}w': power_headline(G, per_day_h, 0.5, e, 7 * w) for e in (0.1, 0.25, 0.4) for w in (4, 6)})
    R['new_fields'] = new_fields_report(P, itt, E, args)
    R['reexplain_proxy'] = reexplain_report(itt)
    return R


def arm_counts(rows, pred):
    return {a: sum(1 for r in rows if r['_arm'] == a and pred(r)) for a in ('advice', 'holdout')}


def new_fields_report(P, itt, E, args):
    base = json.load(open(os.path.join(BASELINE, 'schema.json')))['enums'] if os.path.exists(os.path.join(BASELINE, 'schema.json')) else {}
    keys = collections.defaultdict(collections.Counter)
    for r in P:
        for k in r['new_keys']: keys[k][r['arm']] += 1
    win_ids = {r['id'] for r in P}; enums = collections.defaultdict(collections.Counter)
    for e in E:
        if e['id'] not in win_ids: continue
        s = e['session']
        for l in s.get('lookups') or []:
            for f in ('outcome', 'moment'):
                v = str(l.get(f))
                if v not in base.get(f'lookup.{f}', [v]): enums[f'lookup.{f}'][v if newfields.ENUM.match(v) else '<non-enum>'] += 1
        if str(s.get('arm')) not in base.get('arm', [s.get('arm')]): enums['arm'][str(s.get('arm'))] += 1
    out = dict(new_key_paths={k: dict(v) for k, v in sorted(keys.items())}, new_enum_values={k: dict(v) for k, v in enums.items()})
    out['new_key_paths_unclaimed'] = sorted(k for k in keys if not newfields.claimed(k))
    bs, cs_ = os.path.join(BASELINE, 'activity_summary.json'), data('activity_summary.json')
    if os.path.exists(bs) and os.path.exists(cs_):
        old = newfields.shallow_paths(json.load(open(bs)), 'summary', maxd=2); new = newfields.shallow_paths(json.load(open(cs_)), 'summary', maxd=2)
        out['activity_summary_new_keys'] = sorted({newfields.safe_path(p) for p in new - old})
    ts = [r for r in itt if r['ts_present']]
    out['team_shared'] = dict(
        detected=bool(ts), fields=sorted({f for r in ts for f in r['ts_fields']}),
        sessions_with_field=arm_counts(itt, lambda r: r['ts_present']),
        sessions_served=arm_counts(itt, lambda r: (r['ts_served'] or 0) > 0),
        sessions_withheld=arm_counts(itt, lambda r: (r['ts_withheld'] or 0) > 0),
        notes_served={a: sum(r['ts_served'] or 0 for r in itt if r['_arm'] == a) for a in ('advice', 'holdout')},
        notes_withheld={a: sum(r['ts_withheld'] or 0 for r in itt if r['_arm'] == a) for a in ('advice', 'holdout')},
        leak_holdout_sessions_served=sum(1 for r in itt if r['_arm'] == 'holdout' and (r['ts_served'] or 0) > 0))
    ho = [r for r in itt if r['ho_present']]
    out['handover'] = dict(
        detected=bool(ho), fields=sorted({f for r in ho for f in r['ho_fields']}),
        sessions_delivered=arm_counts(itt, lambda r: (r['ho_delivered'] or 0) > 0),
        handovers_delivered=sum(r['ho_delivered'] or 0 for r in itt), source_sessions=sum(r['ho_sources'] or 0 for r in itt),
        by_harness=dict(collections.Counter(h for r in itt for h in r['ho_harnesses'])),
        handover_arm=dict(collections.Counter(str(r['ho_arm']) for r in ho)),
        handover_arm_raw=dict(collections.Counter(str(r['ho_arm_raw']) for r in ho)))
    H = [dict(r, _arm={'handover': 'advice', 'no_handover': 'holdout'}.get(r['ho_arm'])) for r in P]
    H = [r for r in H if r['_arm']]
    if sum(r['_arm'] == 'advice' for r in H) >= 10 and sum(r['_arm'] == 'holdout' for r in H) >= 10:
        print('  handover ITT block', flush=True)
        b = block(H, 'handover arm (ITT): "advice" = handover, "holdout" = no handover')
        b['reexplain_proxy'] = ratio_metric(H, lambda r: True, lambda r: (int(r['reexplain_proxy']), 1))
        out['handover']['itt'] = b
    shares = [(r['org_holdout_share'], r['org_holdout_share_field']) for r in P if r['org_holdout_share'] is not None]
    out['org_holdout_share'] = dict(detected=bool(shares), values=sorted({s for s, _ in shares}), fields=sorted({f for _, f in shares}))
    return out


def reexplain_report(itt):
    return dict(
        label='PROXY: share of sessions whose first person message restates prior context (keyword/regex), not a measure of re-explaining',
        patterns=dict(restate=RESTATE.pattern, pasted_summary='first message >= 1000 chars, >= 5 heading/bullet/numbered lines, and matches: ' + SUMMARY_WORDS.pattern,
                      auto_continuation_excluded=AUTO_CONT.pattern),
        by_arm=ratio_metric(itt, lambda r: True, lambda r: (int(r['reexplain_proxy']), 1)),
        restate_only=arm_counts(itt, lambda r: r['first_restates']), pasted_summary=arm_counts(itt, lambda r: r['first_pasted_summary']),
        auto_continuation=arm_counts(itt, lambda r: r['first_auto_continuation']),
        sessions=arm_counts(itt, lambda r: True))


# ---------------------------------------------------------------- comparisons + markdown ---------------------
def compare(R, rows, out_name):
    cmp = {}
    bpath = os.path.join(BASELINE, 'sessions_table.json')
    if os.path.exists(bpath):
        B = {r['id']: r for r in json.load(open(bpath))}
        now = {r['id']: r for r in rows}
        P_now = {r['id'] for r in population(rows)}; P_b = {r['id'] for r in population(list(B.values()))}
        newp = [now[i] for i in P_now - P_b]
        cmp['since_baseline_2026_12_16'] = dict(
            person_sessions_then=len(P_b), person_sessions_now=len(P_now),
            new_person_sessions_by_arm=dict(collections.Counter(r['arm'] for r in newp)),
            left_person_sessions_by_arm=dict(collections.Counter(B[i]['arm'] for i in P_b - P_now)),
            left_note='a session leaves when the server reopens it (ended_at back to null) or it ages out; it returns when it ends again',
            new_graded_sessions=sum(1 for r in newp if r['accepted'] + r['corrected'] > 0),
            regraded=sum(1 for i in P_now & P_b if (now[i]['accepted'], now[i]['corrected']) != (B[i]['accepted'], B[i]['corrected'])),
            pr_state_changed=sum(1 for i in P_now & P_b if (now[i]['prs_created'], now[i]['prs_merged']) != (B[i]['prs_created'], B[i]['prs_merged'])),
            newest_session_day=max(r['day'] for r in rows))
        ba = os.path.join(BASELINE, 'results_arms.json')
        if os.path.exists(ba):
            m = json.load(open(ba))[0]['metrics'][PRIMARY]
            cmp['since_baseline_2026_12_16']['primary_then'] = m
    prev = sorted(p for p in glob.glob(os.path.join(OUT, 'readout-*.json')) if os.path.basename(p) != out_name)
    if prev:
        p = json.load(open(prev[-1]))
        cmp['previous_readout'] = dict(file=os.path.basename(prev[-1]), primary=p['itt']['metrics'][PRIMARY],
                                       person_sessions=p['population']['person_sessions'])
    return cmp


def num(x, sign=False): return '–' if x is None or x != x else (f'{x:+.2f}' if sign else f'{x:.2f}')
def pct(x): return '–' if x is None or x != x else f'{100 * x:.1f}%'
def pts(x): return '–' if x is None or x != x else f'{100 * x:+.1f}'
def ci(m): return f'{pts(m["diff"])} [{pts(m["ci"][0])}, {pts(m["ci"][1])}]'


def metric_rows(b, keys):
    s = '| Metric | Advice | Holdout | Diff (pts) [95% CI] |\n|---|---|---|---|\n'
    for k in keys:
        m = b['metrics'][k]
        s += f'| {LABELS.get(k, k)} | {pct(m["advice"])} (n={m["n_advice"]}) | {pct(m["holdout"])} (n={m["n_holdout"]}) | {ci(m)} |\n'
    for k, m in b['medians'].items():
        money = k == 'cost_usd'
        f = (lambda v: '–' if v != v else (f'${v:.2f}' if money else f'{v:g}'))
        d = '–' if m['diff'] != m['diff'] else (f"{m['diff']:+.2f}" if money else f"{m['diff']:+g}")
        lo, hi = m['ci']
        rng = '' if lo != lo else f' [{lo:+.4g}, {hi:+.4g}]'
        name = 'Median cost (USD)' if money else 'Median turns'
        s += f"| {name}, priced sessions | {f(m['advice'])} (n={m['n_advice']}) | {f(m['holdout'])} (n={m['n_holdout']}) | {d}{rng} |\n"
    cov = b['priced_coverage']
    s += f'\nPriced coverage: advice {cov["advice"]["priced"]}/{cov["advice"]["sessions"]}, holdout {cov["holdout"]["priced"]}/{cov["holdout"]["sessions"]} sessions.\n'
    return s


def markdown(R):
    w = R['window']; it = R['itt']; pm = it['metrics'][PRIMARY]; L = []
    L.append(f'# AmpUp Memory holdout readout: org ampup, {R["generated"][:10]}{" (offline)" if R["offline"] else ""}\n')
    L.append(f'Window: {w["since"] or "start of data"} to {w["until"] or "latest"} (sessions {w["first_day"]} to {w["last_day"]}). '
             + ('Forward test window.' if w['since'] else 'No --since given: this is all data, including the pre-test period (exploratory, not the confirmatory test).'))
    aw = R['population'].get('all_withheld') or {}
    if aw.get('on'):
        L.append(f'All memory withheld (third amendment): only sessions whose arm record says the holdout withholds all memory; '
                 f'the window starts {aw["window_start"]}, the day of the first such holdout session (--since given: {aw["since_given"] or "none"}). '
                 f'Dropped: {aw["dropped_unmarked"]} sessions in the window without that record (drawn by a server from before the change).')
    L.append(f'Population: {R["population"]["person_sessions"]} person sessions from {R["population"]["people"]} people; by arm {R["population"]["by_arm"]}. '
             f'Arms other than advice/trial/holdout excluded: {R["population"]["other_arm_values_excluded"] or "none"}. Trial is pooled with advice.\n')
    if R.get('fetch'):
        L.append(f'Fetch: {json.dumps(R["fetch"])}\n')
    hd = R['headline']; hm = hd[REPEATS]; h2 = hd[HEADLINE]
    pop = R['population']
    L.append(f'Dropped: {pop.get("dropped_grader_before_v5", 0)} sessions graded before grader v5 (A8); {pop.get("dropped_contaminated_holdout", 0)} holdout sessions handed a team-shared note'
             + (' or, with all withheld, anything memory holds' if (pop.get('all_withheld') or {}).get('on') else '') + f' (A9, contaminated); '
             f'{pop.get("excluded_accounts", 0)} accounts the org excludes from learning, plus bot/harness/eval accounts by name.\n')
    L.append('## Headline: human interventions per session (ITT by assigned arm)\n')
    ic = hd['interventions_components']
    L.append(f'Corrected requests + interrupts + mid-turn messages, per person session: **served {num(h2["advice"])} vs withheld {num(h2["holdout"])}**, '
             f'difference {num(h2["diff"], True)} [{num(h2["ci"][0], True)}, {num(h2["ci"][1], True)}], **relative drop {pct(h2["rel_drop"])}** [{pct(h2["rel_ci"][0])}, {pct(h2["rel_ci"][1])}] '
             f'(95% person-cluster bootstrap, seed 0; sessions {h2["n_advice"]:g} vs {h2["n_holdout"]:g}). Components served / withheld: corrected {ic["corrected_requests"]["advice"]} / {ic["corrected_requests"]["holdout"]}, '
             f'interrupts {ic["interrupts"]["advice"]} / {ic["interrupts"]["holdout"]}, mid-turn {ic["mid_turn_messages"]["advice"]} / {ic["mid_turn_messages"]["holdout"]}. '
             f'Interrupts and mid-turn messages are read from transcripts, so only harnesses whose transcripts carry the person\'s messages count them: '
             + ', '.join(f'{h} {v["with_person_messages"]}/{v["sessions"]}' for h, v in hd['interrupt_coverage_by_harness']['harnesses'].items()) + '.\n')
    L.append(f'**Verdict: {hd["verdict"]}**\n')
    hp = R.get('headline_power')
    if hp:
        L.append(f'Headline power at a 50% holdout ({hp["criterion"]}; {hp["sims"]} simulations, {hp["sessions_per_day"]:.1f} person sessions a day, '
                 f'{hp["pool_interventions_per_session"] if hp["pool_interventions_per_session"] is None else round(hp["pool_interventions_per_session"], 2)} interventions per session in the {hp["resample_pool"]} pool of {hp["pool_sessions"]}): '
                 + ', '.join(f'{k.replace("true_drop_", "true drop ").replace("pct_", "%, ")} {pct(v)}' for k, v in hp['power'].items()) + '.\n')
    L.append('## Repeat-correction rate (the headline until the second 2026-12-17 amendment; ITT)\n')
    L.append(f'Repeat corrections per 100 person sessions graded by grader v5 (a standing rule a person told their agent that a different person told earlier): '
             f'**served {num(hm["advice"])} vs withheld {num(hm["holdout"])}**, difference {num(hm["diff"], True)} [{num(hm["ci"][0], True)}, {num(hm["ci"][1], True)}], '
             f'relative drop {pct(hm["rel_drop"])} [{pct(hm["rel_ci"][0])}, {pct(hm["rel_ci"][1])}] over the {hm.get("rel_resamples", 0)} of 10,000 resamples with a withheld repeat (95% person-cluster bootstrap, seed 0; '
             f'sessions {hm["n_advice"]:g} vs {hm["n_holdout"]:g}; repeats {hd["repeats_in_window"]["advice"]} vs {hd["repeats_in_window"]["holdout"]}).\n')
    for k, lab in (('repeat_corrections_told_as_corrections_per_100_sessions', 'Repeats told as a correction, per 100 sessions'),
                   ('preventable_repeats_per_100_sessions', f'Repeats of a rule at least {repeats.PREVENTABLE} other people told earlier (what a shared note can prevent), per 100 sessions'),
                   ('rules_told_per_100_sessions', 'Rules told per 100 sessions (repeated or not)'), ('share_of_rules_that_repeat', 'Share of rules told that repeat a teammate\'s')):
        m = hd[k]; sc = 100 if k.startswith('share') else 1
        L.append(f'- {lab}: served {num(sc * m["advice"])} vs withheld {num(sc * m["holdout"])}, {num(sc * m["diff"], True)} [{num(sc * m["ci"][0], True)}, {num(sc * m["ci"][1], True)}]')
    t = hd['totals_all_history']
    L.append(f'\nAll history, both arms: {t.get("rules", 0)} rules told, {t.get("repeats", 0)} repeats ({t.get("correction_repeats", 0)} told as corrections, {t.get("preventable_repeats", 0)} after {repeats.PREVENTABLE}+ other tellers), '
             f'{t.get("sessions_graded_v5", 0)} person sessions graded by v5; match threshold {t.get("threshold")}.\n')
    L.append('## Correction share (A1 primary; secondary since the 2026-12-17 amendment)\n')
    L.append(f'Correction share of graded requests, corrected / (accepted + corrected), ratio of sums: **advice {pct(pm["advice"])} vs holdout {pct(pm["holdout"])}, '
             f'{ci(pm)} pts** (95% person-cluster bootstrap, 10,000 resamples, seed 0; graded requests {pm["n_advice"]} vs {pm["n_holdout"]}).\n')
    L.append('## Secondary (ITT)\n'); L.append(metric_rows(it, SECONDARY))
    eq = R['equal_weight']
    L.append('## Equal-weight per person\n')
    if eq.get('people_counted'):
        L.append(f'People with at least {eq["min_holdout_graded"]} holdout graded requests: {eq["people_counted"]}. Mean of per-person differences '
                 f'{pts(eq["mean"])} pts [{pts(eq["mean_ci"][0])}, {pts(eq["mean_ci"][1])}], median {pts(eq["median"])}. '
                 f'Lower with advice: {eq["lower"]}; higher: {eq["higher"]}; equal: {eq["equal"]}.\n')
    else:
        L.append(f'No person has {eq["min_holdout_graded"]} holdout graded requests yet.\n')
    L.append('| Person | Sessions adv / hold | Holdout share | Graded req. adv / hold | Correction share adv / hold | Diff (pts) | Counted |\n|---|---|---|---|---|---|---|')
    for p in R['per_person']:
        L.append(f'| {p["person"]} | {p["sessions_advice"]} / {p["sessions_holdout"]} | {pct(p["holdout_share"])} | {p["graded_advice"]} / {p["graded_holdout"]} | '
                 f'{pct(p["cs_advice"])} / {pct(p["cs_holdout"])} | {pts(p["diff"])} | {"yes" if p["counted"] else ""} |')
    s = R.get('sensitivity_drop_heaviest_holdout')
    if s:
        L.append(f'\n## Sensitivity: drop the person with the most holdout graded requests\n\nDropping {s["person"]} ({s["holdout_graded"]} holdout graded requests): '
                 f'advice {pct(s["primary"]["advice"])} vs holdout {pct(s["primary"]["holdout"])}, {ci(s["primary"])} pts.\n')
    c = R['checks']
    L.append('## Population checks\n')
    L.append('| Week | Sessions | Holdout share | Graded sessions |\n|---|---|---|---|')
    for x in c['weekly']: L.append(f'| {x["week"]} | {x["sessions"]} | {pct(x["holdout_share"])} | {x["graded_sessions"]} |')
    t = c['threads']; rs = c['routed_share']
    L.append(f'\nPer-person holdout share: see the per-person table. Threads with several parts: {t["multi_part"]}; whose parts cross arms: {t["crossing_arms"]} '
             f'({t["sessions_in_crossing_threads"]} sessions). Primary without them: {ci(t["primary_without_crossing_threads"])} pts.')
    L.append(f'Routed share by arm: advice {pct(rs["advice"])} vs holdout {pct(rs["holdout"])}, {ci(rs)} pts (routing should not depend on arm).\n')
    L.append('## Routed-only diagnostic (not randomised; for diagnosis only)\n')
    L.append(metric_rows(R['routed_only_diagnostic'], [PRIMARY] + SECONDARY))
    pw = R['power']
    L.append('## Power so far\n')
    L.append(f'{pw["graded_sessions_per_day"]:.1f} graded sessions per day over {pw["graded_days"]} days; observed holdout share {pct(pw["holdout_share_observed"])}; '
             f'org holdout share exposed: {pct(pw["org_holdout_share_exposed"]) if pw["org_holdout_share_exposed"] is not None else "not exposed"}. '
             f'Elapsed test days: {pw["elapsed_days"]}. Effect: {pw["effect"]}; target power 80%; {pw["sims"]} simulations x {pw["bootstrap_per_sim"]} bootstrap, resampling {pw["resample_pool"]}.\n')
    L.append('| Holdout share | Weeks to 80% (total) | Weeks left | Power 25% drop at 4 / 6 wk | Power 15% drop at 6 wk |\n|---|---|---|---|---|')
    for name, sc in pw['scenarios'].items():
        left = '–' if sc['weeks_left'] is None else f"{sc['weeks_left']:.1f}"
        tot = sc['weeks_total'] if sc['weeks_total'] else '> 104'
        fx = sc['fixed']
        L.append(f'| {pct(sc["share"])} ({name.replace("_", " ")}) | {tot} | {left} | {pct(fx["25pct_4w"])} / {pct(fx["25pct_6w"])} | {pct(fx["15pct_6w"])} |')
    nf = R['new_fields']
    L.append('\n## New engine fields\n')
    L.append(f'New key paths since the Dec 16 schema: {len(nf["new_key_paths"])}' + (''.join(f'\n- `{k}`: sessions by arm {v}' for k, v in nf['new_key_paths'].items())) + '\n')
    L.append(f'New key paths no reader claimed (look at these by hand): {len(nf["new_key_paths_unclaimed"])}. '
             f'New keys in the activity summary: {nf.get("activity_summary_new_keys") or "none"}.\n')
    L.append(f'New enum values: {nf["new_enum_values"] or "none"}\n')
    ts = nf['team_shared']
    L.append(f'**Team-shared notes**: {"detected (" + ", ".join(ts["fields"]) + ")" if ts["detected"] else "not detected yet"}. Sessions with team-shared notes served: '
             f'advice {ts["sessions_served"]["advice"]}, holdout {ts["sessions_served"]["holdout"]}; withheld: advice {ts["sessions_withheld"]["advice"]}, holdout {ts["sessions_withheld"]["holdout"]}. '
             f'Holdout sessions that were served one (should be 0): {ts["leak_holdout_sessions_served"]}.\n')
    ho = nf['handover']
    L.append(f'**Handover**: {"detected (" + ", ".join(ho["fields"]) + ")" if ho["detected"] else "not detected yet"}. Sessions given a handover: advice arm {ho["sessions_delivered"]["advice"]}, '
             f'holdout arm {ho["sessions_delivered"]["holdout"]}; handovers {ho["handovers_delivered"]}, source sessions {ho["source_sessions"]}, by harness {ho["by_harness"] or "–"}; '
             f'handover arm {ho["handover_arm"] or "–"}.\n')
    if ho.get('itt'):
        L.append('Handover vs no handover (ITT; "Advice" column = handover, "Holdout" column = no handover):\n')
        L.append(metric_rows(ho['itt'], [PRIMARY] + SECONDARY))
        rp = ho['itt']['reexplain_proxy']
        L.append(f'Re-explaining proxy: handover {pct(rp["advice"])} vs none {pct(rp["holdout"])}, {ci(rp)} pts.\n')
    oh = nf['org_holdout_share']
    L.append(f'**Org holdout share**: {"detected " + str(oh["values"]) + " in " + ", ".join(oh["fields"]) if oh["detected"] else "not exposed yet"}.\n')
    rx = R['reexplain_proxy']; b = rx['by_arm']
    L.append('## Re-explaining (proxy)\n')
    L.append(f'{rx["label"]}. Advice {pct(b["advice"])} vs holdout {pct(b["holdout"])} of sessions, {ci(b)} pts. '
             f'Restating phrase: {rx["restate_only"]}; pasted summary: {rx["pasted_summary"]}; inserted by harness or engine (not counted): {rx["auto_continuation"]}; sessions {rx["sessions"]}. '
             'Patterns are in the JSON.\n')
    cm = R.get('comparison') or {}
    if cm:
        L.append('## Change\n')
        sb = cm.get('since_baseline_2026_12_16')
        if sb:
            L.append(f'Since the Dec 16 snapshot: person sessions {sb["person_sessions_then"]} to {sb["person_sessions_now"]}; new by arm {sb["new_person_sessions_by_arm"] or "none"}; left (reopened or gone) {sb["left_person_sessions_by_arm"] or "none"}; '
                     f'new graded sessions {sb["new_graded_sessions"]}; regraded {sb["regraded"]}; PR state changed {sb["pr_state_changed"]}. '
                     + (f'Primary then {ci(sb["primary_then"])} pts, now {ci(pm)} pts.' if sb.get('primary_then') else ''))
        pr = cm.get('previous_readout')
        if pr:
            L.append(f'\nPrevious readout ({pr["file"]}): primary {ci(pr["primary"])} pts on {pr["person_sessions"]} person sessions.')
    return '\n'.join(L) + '\n'


def main():
    ap = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    ap.add_argument('--since'); ap.add_argument('--until'); ap.add_argument('--offline', action='store_true')
    ap.add_argument('--all-withheld', action='store_true',
                    help='only sessions drawn after the holdout withholds all memory; the window starts at the first such holdout session')
    args = ap.parse_args()
    for d in (args.since, args.until):
        if d: dt.date.fromisoformat(d)
    os.makedirs(OUT, exist_ok=True); os.makedirs(CONV, exist_ok=True)
    fetch_log = None
    if args.offline:
        E = json.load(open(data('activity_entries.json')))
    else:
        print('fetching activity', flush=True); E, alog = fetch_activity()
        print('fetching conversations', flush=True); fetch_log = dict(activity=alog, conversations=fetch_convs(E))
        # The accounts the org keeps out of what the team learns (a shared login): kept out of the population too.
        st = admin.admin({'op': 'show'})['view'].get('settings') or {}
        atomic_json(sorted(st.get('advice_learn_exclude') or []), data('excluded_accounts.json'))
        fetch_log['org_settings'] = {k: st.get(k) for k in ('advice_holdout', 'handover_holdout', 'share_people', 'advice_learn_people')}
    if not os.path.exists(data('excluded_accounts.json')):
        sys.exit('data/excluded_accounts.json is missing: run once without --offline (it reads the org\'s advice_learn_exclude)')
    print('building table', flush=True)
    rows = build_rows(E)
    atomic_json(rows, data('sessions_table.json'))
    lab = people_labels(population(rows))
    name = f'readout-{dt.date.today().isoformat()}{"-offline" if args.offline else ""}'
    R = readout(rows, E, lab, args, fetch_log)
    R['comparison'] = compare(R, rows, name + '.json')
    atomic_json(R, os.path.join(OUT, name + '.json'), indent=1)
    md = markdown(R)
    with open(os.path.join(OUT, name + '.md'), 'w') as f: f.write(md)
    print(md)
    print('wrote', os.path.join(OUT, name + '.json'), 'and .md')


if __name__ == '__main__':
    main()
