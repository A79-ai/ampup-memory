"""One row per person session: arm, routing, per-request grades, outcome, PRs, usage.

The row logic of the Dec 16 analysis is unchanged; rows also carry the engine fields being added now (team-shared
notes, handover, org holdout share), read defensively by `newfields`, and the re-explaining proxy flags. Rows keep
the order of the activity entries (the person-cluster bootstrap draws people in row order).
"""
import json, os, re, sys, collections, datetime as dt
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from paths import DATA, CONV, data
import newfields

PEOPLE_H = {'claude-code', 'codex', 'claude-ai', 'cursor', 'chatgpt', 'claude-code-desktop', 'opencode', 'Codex desktop',
            'cowork', 'claude-cowork', 'claude-user'}
PROGRAM = re.compile(r"^\s*(Grade |You judge how advice|You answer questions about a company|A team-memory service gave|latency check|Advice for this kind of question \(learned|You write advice for|You grade one moment|You are a senior on-call engineer writing|Review this change for security|<scheduled-task|Running text: a note|Use your tool search \(if you have one\) to find every tool|Score |You are grading|Judge )", re.I)
# Programs, not people: a bot's or a harness's account (by its name), and the accounts the org's `advice_learn_exclude`
# setting names (a shared login), which the online readout saves to data/excluded_accounts.json.
# Lookup outcomes (engine `advice_lookups::outcome`) that mean something memory holds went into the session.
PUSHED_OUTCOMES = {'served', 'served_own', 'served_procedures', 'revisited', 'step_handed', 'recalled', 'team_shared'}
PROGRAM_ACCOUNT = re.compile(r'(^|[-_.+])(bot|harness|eval|e2e)([-_.+@]|$)', re.I)


def excluded_accounts():
    p = data('excluded_accounts.json')
    return set(json.load(open(p))) if os.path.exists(p) else set()


def program_account(user, excluded):
    return user in excluded or bool(PROGRAM_ACCOUNT.search(user.split('@')[0] + '@'))

# --- re-explaining proxy (transparent keyword measure; a proxy, not a measurement of re-explaining) -------------
# Person-typed openers that restate or point back to prior context.
RESTATE = re.compile(
    r"\b(continu(e|ing) (from|where|with (the|our|my) (previous|last|earlier))|continuing\b|as before\b|as we discussed|"
    r"as discussed|where (we|i|you) left off|left off\b|pick(ing)? (it |this |things )?(back )?up (where|from)|"
    r"resum(e|ing) (the|our|my|from|where)|carry(ing)? on (from|with)|"
    r"(from|in) (the|our|my) (last|previous|earlier|prior|other) (session|chat|conversation|thread)|"
    r"(last|previous|earlier|prior) (session|chat|conversation|thread)|recap\b|"
    r"context from (the|our|my|a) |here'?s (the|a) summary)", re.I)
# Inserted by the harness or the engine (compaction summary, retry after an error, a split's background), counted
# separately: the person typed nothing.
AUTO_CONT = re.compile(r"continued from a previous conversation|ran out of context|^This session is being continued|"
                       r"Something went wrong while you were working|response above was cut off|"
                       r"Resume directly from where it stops|^Background \(from the session that started this one\)", re.I)
# A pasted summary: a long first message laid out as a status write-up.
SUMMARY_WORDS = re.compile(r"\b(summary|context|so far|status|progress|completed|next steps|done so far|background)\b", re.I)
FIRST_USER = re.compile(r'(?m)^User: (.*(?:\n(?!(?:Claude:|User:|Assistant:|  advice|  tool|    ->|Outcome:)).*)*)')


def first_user_message(text, q):
    for m in FIRST_USER.finditer(text or ''):
        s = m.group(1).strip()
        if not s or s.startswith('[Request interrupted') or s.startswith('Tool loaded'):
            continue
        return s
    return (q or '').strip()


def reexplain_flags(first):
    head = first[:2000]
    auto = bool(AUTO_CONT.search(head))
    pasted = (not auto and not first.startswith('<') and len(first) >= 1000 and bool(SUMMARY_WORDS.search(first[:3000]))
              and (len(re.findall(r'(?m)^\s*(#{1,4} |[-*] |\d+\. )', first)) >= 5))
    restate = (not auto and not first.startswith('<') and bool(RESTATE.search(head)))
    return dict(first_auto_continuation=auto, first_restates=restate, first_pasted_summary=pasted,
                reexplain_proxy=(restate or pasted), first_len=len(first))


def load_conv(eid):
    p = os.path.join(CONV, f'{eid}.json')
    return json.load(open(p)) if os.path.exists(p) else None


def build_rows(E):
    rows = []
    for e in E:
        if e['kind'] != 'session': continue
        s = e['session']
        if s['harness'] not in PEOPLE_H or not s.get('ended_at'): continue
        c = load_conv(e['id'])
        cs = (c or {}).get('session') or s
        q = (e.get('question') or '')
        text = (c or {}).get('transcript_text') or ''
        program = bool(PROGRAM.search(q)) or bool(PROGRAM.search(text.split('User:', 1)[1][:300] if 'User:' in text else ''))
        v = cs.get('verdicts') or {}
        g = collections.Counter(x.get('grade') for x in ((v.get('tasks') or {}).get('graded') or []))
        acc = g['accepted'] + g['go_ahead']; cor = g['corrected']
        by_req = None
        if acc or cor: by_req = False if cor > acc else (True if acc > 0 else None)
        team_served = [k for k in (cs.get('served') or []) if not k.startswith('mine:')]
        team_withheld = [k for k in (cs.get('withheld') or []) if not k.startswith('mine:')]
        prs = cs.get('prs') or []
        created = [x for x in prs if x.get('how') in ('created', 'opened')]
        merged = [x for x in prs if 'merged' in json.dumps(x)]
        u = cs.get('usage') or {}
        user_turns = len(re.findall(r'(?m)^User: ', text))
        interrupts = len(re.findall(r'(?m)^User: \[Request interrupted', text))
        mid_turn = len(re.findall(r'(?m)^User: The user sent a new message while you were working', text))
        first = first_user_message(text, q)
        asked = dt.datetime.fromtimestamp(e['asked_at'] / 1e6, dt.timezone.utc)
        row = dict(
            id=e['id'], user=e['user'], harness=s['harness'], arm=s['arm'],
            # What its arm withholds, as drawn at its start (engine ARM_VERSION): 2, the holdout arm is handed nothing
            # memory holds; None, from before (the holdout withheld the team's notes alone) or no holdout ran.
            arm_version=cs.get('arm_version', s.get('arm_version')),
            # What memory pushed into it: notes served (the team's or its own) and lookups that handed something.
            pushed=len(cs.get('served') or []) + sum(1 for l in (cs.get('lookups') or [])
                                                     if (l or {}).get('outcome') in PUSHED_OUTCOMES),
            asked=e['asked_at'], ended=cs.get('ended_at'), week=asked.strftime('%G-W%V'),
            day=asked.strftime('%Y-%m-%d'), updated=e.get('updated_at'),
            thread=cs.get('thread'), split=cs.get('split'), ended_by=cs.get('ended_by'),
            program=program, has_conv=c is not None, has_text=bool(text), user_turns=user_turns, interrupts=interrupts, mid_turn=mid_turn,
            grader_v=(v.get('tasks') or {}).get('v'),
            routed=bool(team_served or team_withheld), team_served=len(team_served), team_withheld=len(team_withheld),
            own_served=len([k for k in (cs.get('served') or []) if k.startswith('mine:')]),
            first_kind=(team_served or team_withheld or [None])[0],
            grades=dict(g), accepted=acc, corrected=cor, declined=g['declined'], neither=g['neither'],
            by_requests=by_req, judge=v.get('outcome'), outcome_by=v.get('outcome_by'),
            reward=e.get('reward'), reward_reason=e.get('reward_reason'), rating=e.get('rating'),
            n_prs=len(prs), prs_created=len(created), prs_merged=len(merged),
            cost=u.get('cost_usd') if u.get('priced') else None, priced=bool(u.get('priced')),
            tokens=u.get('tokens'), turns=u.get('turns'),
            tool_calls=u.get('tool_calls'), tool_errors=u.get('tool_errors'),
            mem_tool_calls=sum(v2.get('calls', 0) for k2, v2 in (u.get('tools') or {}).items() if re.search(r'ampup|memstore|memory', k2, re.I)),
            notes_verdict={k: {'applied': n.get('applied'), 'helped': n.get('helped'), 'redundant': n.get('redundant')} for k, n in (v.get('notes') or {}).items()},
            q=q[:300])
        row.update(reexplain_flags(first))
        row.update(newfields.extract(e, c))
        rows.append(row)
    return rows


def population(rows):
    """The headline population: person sessions, not program prompts or program accounts, with a person turn."""
    ex = excluded_accounts()
    return [r for r in rows if not r['program'] and not program_account(r['user'], ex) and (r['user_turns'] > 0 or r['q'].strip())]


if __name__ == '__main__':
    E = json.load(open(os.path.join(DATA, 'activity_entries.json')))
    rows = build_rows(E)
    json.dump(rows, open(os.path.join(DATA, 'sessions_table.json'), 'w'))
    print(len(rows), 'rows;', sum(r['has_conv'] for r in rows), 'with conversation;', sum(r['program'] for r in rows), 'program-like')
