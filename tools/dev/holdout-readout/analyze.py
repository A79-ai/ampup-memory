import json,random,statistics as st,collections,sys
import os as _os, sys as _sys; _sys.path.insert(0, _os.path.dirname(_os.path.abspath(__file__)))
def arm(r,pool_trial=True):
    # Whitelist: an arm value other than advice/trial/holdout is never pooled into either side.
    if r['arm']=='holdout': return 'holdout'
    if r['arm']=='advice' or (r['arm']=='trial' and pool_trial): return 'advice'
    return None
# metric: (name, filter, value) -> ratio-of-sums per arm
M={
 'correction_share_of_graded_requests': (lambda r:r['accepted']+r['corrected']>0, lambda r:(r['corrected'], r['accepted']+r['corrected'])),
 'sessions_with_any_correction': (lambda r:r['accepted']+r['corrected']>0, lambda r:(int(r['corrected']>0),1)),
 'failed_by_requests': (lambda r:r['by_requests'] is not None, lambda r:(int(r['by_requests'] is False),1)),
 'judge_succeeded': (lambda r:r['judge'] in ('succeeded','failed','unclear'), lambda r:(int(r['judge']=='succeeded'),1)),
 'judge_failed': (lambda r:r['judge'] in ('succeeded','failed','unclear'), lambda r:(int(r['judge']=='failed'),1)),
 'pr_merged_given_pr_created': (lambda r:r['prs_created']>0, lambda r:(int(r['prs_merged']>0),1)),
 'sessions_opening_a_pr': (lambda r:True, lambda r:(int(r['prs_created']>0),1)),
 'tool_errors_per_call': (lambda r:(r['tool_calls'] or 0)>0, lambda r:(r['tool_errors'] or 0, r['tool_calls'])),
}
MED={'cost_usd':'cost','turns':'turns','tokens':'tokens'}
def by_person(rows,f,val):
    d=collections.defaultdict(lambda:{'advice':[0,0],'holdout':[0,0]})
    for r in rows:
        a=r['_arm']
        if a and f(r):
            n,dn=val(r); d[r['user']][a][0]+=n; d[r['user']][a][1]+=dn
    return d
def ratio(d,users,a):
    n=sum(d[u][a][0] for u in users); dn=sum(d[u][a][1] for u in users)
    return n/dn if dn else float('nan'), dn
def boot(d,B=10000,seed=0):
    rng=random.Random(seed); us=list(d); diffs=[]
    for _ in range(B):
        s=[rng.choice(us) for _ in us]
        a,_=ratio(d,s,'advice'); h,_=ratio(d,s,'holdout')
        if a==a and h==h: diffs.append(a-h)
    diffs.sort(); return diffs[int(.025*len(diffs))], diffs[int(.975*len(diffs))]
def medboot(rows,key,B=4000,seed=0):
    per=collections.defaultdict(lambda:{'advice':[],'holdout':[]})
    for r in rows:
        if r['_arm'] and r[key] is not None: per[r['user']][r['_arm']].append(r[key])
    us=list(per); rng=random.Random(seed)
    def med(users,a):
        v=[x for u in users for x in per[u][a]]; return st.median(v) if v else float('nan'), len(v)
    ma,na=med(us,'advice'); mh,nh=med(us,'holdout'); ds=[]
    for _ in range(B):
        s=[rng.choice(us) for _ in us]; a,_=med(s,'advice'); h,_=med(s,'holdout')
        if a==a and h==h: ds.append(a-h)
    ds.sort(); return ma,na,mh,nh,ds[int(.025*len(ds))],ds[int(.975*len(ds))]
