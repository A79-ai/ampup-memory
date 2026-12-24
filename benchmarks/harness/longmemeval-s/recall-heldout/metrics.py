import json,sys,os,statistics as st
here="/private/tmp/claude-501/s/306871806611/scratchpad/rh"
def load(c,name):
    g=json.load(open(f"{here}/{c}/gold.json")); o=json.load(open(f"{here}/out-{name}.json")); return g,o
def score(g,o,k):
    r={}
    for q,x in o.items():
        ids=[y["episode_id"] for y in x["rows"][:k]]; e=g[q]["evidence"]; h=sum(i in ids for i in e)
        r[q]=(h>0,h==len(e),h/len(e))
    return r
if __name__=="__main__":
    c,*names=sys.argv[1:]
    for n in names:
        g,o=load(c,n); s=f"{n:22} n={len(o)} rows={st.mean(len(x['rows']) for x in o.values()):.1f} "
        for k in (5,10,20,50):
            r=score(g,o,k); s+=f"| @{k} any {100*st.mean(v[0] for v in r.values()):.1f} all {100*st.mean(v[1] for v in r.values()):.1f} frac {100*st.mean(v[2] for v in r.values()):.1f} "
        print(s)
