"""shown.py <corpus> <run>...: of evidence exchanges returned, how much of the evidence turn the row's text holds."""
import json,sys,statistics as st,re
c,*names=sys.argv[1:]
J=json.load(open('/Users/rahul/ampup/data/longmemeval_s_cleaned.json')); D={q['question_id']:q for q in J}
g=json.load(open(f'{c}/gold.json')); body={}
want={e for v in g.values() for e in v['evidence']}
for l in open(f'{c}/episodes.jsonl'):
    e=json.loads(l)
    if e['episode_id'] in want: body[e['episode_id']]=e['body']
W=lambda s:re.sub(r'\s+',' ',s)
for n in names:
    o=json.load(open(f'out-{n}.json')); cov=[];lost=[];chars=[]
    for q,x in o.items():
        turns=[W(f"{t['role']}: {t['content']}") for s in D[q]['haystack_sessions'] for t in s if t.get('has_answer')]
        chars.append(sum(len(r['text']) for r in x['rows'])); qc=[]
        rows={r['episode_id']:W(r['text']) for r in x['rows']}
        for e in g[q]['evidence']:
            if e not in rows: qc.append(0); continue
            t=next((t for t in turns if t in W(body[e])),None)
            if not t: continue
            gr=[t[i:i+40] for i in range(0,max(1,len(t)-39),20)]; qc.append(sum(s in rows[e] for s in gr)/len(gr))
            cov.append(qc[-1])
            if qc[-1]<.5: lost.append((q,g[q]['type'],round(qc[-1],2),len(t),g[q]['question'][:80]))
    print(f'{n:14}','returned evidence turns',len(cov),'mean shown',round(st.mean(cov),3),'under half shown',len(lost),'median chars',st.median(chars))
    if len(names)==1: [print('  ',l) for l in lost]
