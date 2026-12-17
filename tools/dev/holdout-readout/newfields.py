"""Defensive readers for engine fields that are being added now and whose names aren't final.

Team-shared notes (served / withheld in the holdout), a handover delivered to a session (and its own arm), and the
org's holdout share. Each reader matches key names by pattern and keeps counts, short enum values and harness names
only: never a value that could be text (a handover payload may be a summary of someone's session).
"""
import json, os, re, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from paths import DATA

TEAM_SHARED_KEY = re.compile(r'team.?shared|shared.?(notes?|rules?|served|withheld)|(^|_)shared(_|$)|standing.?rules?|team.?rules?|team.?notes?|team.?remembered|remembered.?team', re.I)
HANDOVER_KEY = re.compile(r'hand.?(over|off)', re.I)
HOLDOUT_SHARE_KEY = re.compile(r'holdout.?(share|pct|percent|rate|fraction|ratio)|(share|pct|percent|rate|fraction|ratio).?(of.?)?holdout', re.I)
# `team:<org>/<team>#...` keys are team-scoped notes that predate this change (routed and withheld already).
TEAM_NOTE_PREFIX = re.compile(r'^(shared|rules?|standing)[^:/]*:', re.I)
TEAM_LOOKUP_OUTCOME = re.compile(r'team|shared|rule', re.I)
# Maps whose keys are data (note keys, tool names), not schema: never searched by key name.
DATA_MAPS = {'served_versions', 'notes', 'tools', 'advice_effect', 'savings', 'usage', 'lookups', 'fires', 'prs',
             'thread_sessions', 'episodes', 'cited', 'graded'}
KEYED_BY_DATA = {'served_versions', 'notes', 'tools'}
ENUM = re.compile(r'^[A-Za-z][A-Za-z0-9_\-]{0,23}$')
TREAT = {'handover', 'on', 'delivered', 'served', 'advice', 'yes', 'true', 'treatment', 'with', 'with_handover'}
CONTROL = {'none', 'holdout', 'withheld', 'off', 'no', 'false', 'control', 'without', 'no_handover', 'without_handover'}

_baseline = None
def baseline_paths():
    """Shallow key paths (depth <= 3) seen in the Dec 16 payloads."""
    global _baseline
    if _baseline is None:
        p = os.path.join(DATA, 'baseline-2026-12-16', 'schema.json')
        allp = json.load(open(p))['paths'] if os.path.exists(p) else []
        _baseline = {x for x in allp if x.count('.') <= 3 and '*' not in x}
    return _baseline

def shallow_paths(o, p, depth=0, maxd=3):
    out = set()
    if depth >= maxd: return out
    if isinstance(o, dict):
        for k, v in o.items():
            q = f'{p}.{k}'; out.add(q)
            if k not in KEYED_BY_DATA: out |= shallow_paths(v, q, depth + 1, maxd)
    elif isinstance(o, list):
        for x in o[:20]: out |= shallow_paths(x, p + '[]', depth + 1, maxd)
    return out

def find_keys(o, rx, depth=0, maxd=3, path=''):
    """(path, key, value) for every key matching rx, not descending into data maps."""
    hits = []
    if depth >= maxd or not isinstance(o, dict): return hits
    for k, v in o.items():
        if k in DATA_MAPS: continue
        q = f'{path}.{k}' if path else k
        if rx.search(k): hits.append((q, k, v))
        elif isinstance(v, dict): hits += find_keys(v, rx, depth + 1, maxd, q)
    return hits

def count(v):
    if v is None or v is False: return 0
    if v is True: return 1
    if isinstance(v, (int, float)): return int(v)
    if isinstance(v, (list, dict, str)): return len(v) if not isinstance(v, str) else int(bool(v.strip()))
    return 0

def norm_arm(v):
    if isinstance(v, bool): return ('handover' if v else 'no_handover'), str(v).lower()
    if not isinstance(v, str): return None, None
    s = v.strip().lower(); raw = s if ENUM.match(s) else None
    if s in TREAT: return 'handover', raw
    if s in CONTROL: return 'no_handover', raw
    return 'other', raw

def first_with(dicts, rx):
    """The first copy (conversation before activity entry) that has a matching key: never both copies."""
    return [next((d for d in dicts if find_keys(d, rx)), {})]


def team_shared(sessions, tops):
    served = withheld = 0; present = False; fields = set()
    for d in first_with(sessions, TEAM_SHARED_KEY) + first_with(tops, TEAM_SHARED_KEY):
        for q, k, v in find_keys(d, TEAM_SHARED_KEY):
            present = True; fields.add(q)
            if re.search(r'withh|held', k, re.I): withheld += count(v)
            elif isinstance(v, dict) and any(re.search(r'serv|withh|held', x, re.I) for x in v):
                for x, y in v.items():
                    if re.search(r'withh|held', x, re.I): withheld += count(y)
                    elif re.search(r'serv', x, re.I): served += count(y)
            else: served += count(v)
    for d in ([] if present else sessions[:1]):  # fallbacks only when no explicit field names the notes
        s_pref = [k for k in (d.get('served') or []) if isinstance(k, str) and TEAM_NOTE_PREFIX.match(k)]
        w_pref = [k for k in (d.get('withheld') or []) if isinstance(k, str) and TEAM_NOTE_PREFIX.match(k)]
        if s_pref or w_pref:
            present = True; fields.add('served/withheld key prefix'); served += len(s_pref); withheld += len(w_pref)
        lk = [l for l in (d.get('lookups') or []) if TEAM_LOOKUP_OUTCOME.search(str(l.get('outcome') or ''))]
        if lk:
            present = True; fields.add('lookups.outcome')
            served += sum(1 for l in lk if 'withh' not in l['outcome']); withheld += sum(1 for l in lk if 'withh' in l['outcome'])
    return dict(ts_present=present, ts_served=served if present else None, ts_withheld=withheld if present else None,
                ts_fields=sorted(fields))

def handover(sessions, tops):
    present = False; arm = arm_raw = None; delivered = 0; sources = set(); harnesses = set(); fields = set()
    for d in first_with(sessions, HANDOVER_KEY) + first_with(tops, HANDOVER_KEY):
        for q, k, v in find_keys(d, HANDOVER_KEY):
            present = True; fields.add(q)
            if re.search(r'arm|group|variant', k, re.I) and not isinstance(v, (dict, list)):
                arm, arm_raw = norm_arm(v); continue
            if isinstance(v, dict):
                for x, y in v.items():
                    if re.search(r'^(arm|group|variant)$', x, re.I): arm, arm_raw = norm_arm(y)
                    elif re.search(r'harness', x, re.I):
                        for h in (y if isinstance(y, list) else [y]):
                            if isinstance(h, str) and ENUM.match(h.replace(' ', '_')): harnesses.add(h)
                    elif re.search(r'source|from|sessions|ids', x, re.I) and isinstance(y, list):
                        for it in y:
                            sid = it if isinstance(it, str) else (it.get('session') or it.get('id') or it.get('from')) if isinstance(it, dict) else None
                            if isinstance(sid, str): sources.add(sid)
                            if isinstance(it, dict) and isinstance(it.get('harness'), str) and ENUM.match(it['harness'].replace(' ', '_')): harnesses.add(it['harness'])
                    elif re.search(r'^(count|n|delivered|items)$', x, re.I) and isinstance(y, (int, list)):
                        delivered = max(delivered, count(y))
                delivered = max(delivered, 1 if any(v.values()) else 0, len(sources))
            elif isinstance(v, list):
                delivered = max(delivered, len(v))
                for it in v:
                    if isinstance(it, dict):
                        sid = it.get('session') or it.get('id') or it.get('from') or it.get('source')
                        if isinstance(sid, str): sources.add(sid)
                        if isinstance(it.get('harness'), str) and ENUM.match(it['harness'].replace(' ', '_')): harnesses.add(it['harness'])
                    elif isinstance(it, str) and re.match(r'^[0-9a-f\-]{16,}$', it): sources.add(it)
            else:
                delivered = max(delivered, count(v))
    for d in sessions[:1]:
        if isinstance(d.get('arm'), str) and HANDOVER_KEY.search(d['arm']):
            present = True; fields.add('session.arm value')
            arm, arm_raw = norm_arm('no_handover' if re.search(r'no|hold|without', d['arm']) else 'handover')
        lk = [l for l in (d.get('lookups') or []) if HANDOVER_KEY.search(str(l.get('moment') or '') + str(l.get('outcome') or ''))]
        if lk:
            present = True; fields.add('lookups.moment/outcome'); delivered = max(delivered, len(lk))
    return dict(ho_present=present, ho_arm=arm, ho_arm_raw=arm_raw, ho_delivered=delivered if present else None,
                ho_sources=len(sources) if present else None, ho_harnesses=sorted(harnesses), ho_fields=sorted(fields))

BARE_HOLDOUT = re.compile(r'^holdout$', re.I)
def holdout_share(*dicts):
    for d in dicts:
        for q, k, v in find_keys(d or {}, HOLDOUT_SHARE_KEY, maxd=4):
            if isinstance(v, (int, float)) and not isinstance(v, bool):
                return float(v) / (100.0 if v > 1 else 1.0), q
        # the client's status line reads a bare `holdout` number as the share; a float in [0, 1] only (never a count)
        for q, k, v in find_keys(d or {}, BARE_HOLDOUT, maxd=4):
            if isinstance(v, float) and 0.0 <= v <= 1.0:
                return v, q
    return None, None


SAFE_SEG = re.compile(r'^[A-Za-z_][A-Za-z0-9_]{0,40}(\[\])?$')
def safe_path(p):
    """A key path with every segment that isn't a plain identifier (a note key, an id, an email) shown as `*`."""
    return '.'.join(x if SAFE_SEG.match(x) else '*' for x in p.split('.'))


def claimed(p):
    return bool(TEAM_SHARED_KEY.search(p) or HANDOVER_KEY.search(p) or HOLDOUT_SHARE_KEY.search(p) or p.split('.')[-1].lower() == 'holdout')

def extract(entry, conv):
    sessions = [x for x in ((conv or {}).get('session'), entry.get('session')) if isinstance(x, dict)]
    tops = [{k: v for k, v in x.items() if k != 'session'} for x in (conv, entry) if isinstance(x, dict)]
    out = {}
    out.update(team_shared(sessions, tops))
    out.update(handover(sessions, tops))
    share, where = holdout_share(*sessions, *tops)
    out['org_holdout_share'] = share; out['org_holdout_share_field'] = where
    seen = shallow_paths(entry, 'entry') | (shallow_paths(conv, 'conv') if conv else set())
    base = baseline_paths()
    out['new_keys'] = sorted({safe_path(p) for p in seen if p not in base}) if base else []
    return out
