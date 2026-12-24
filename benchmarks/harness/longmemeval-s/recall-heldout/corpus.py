"""LongMemEval-S -> corpus: one episode per exchange (a user turn and the reply), one team scope per question.
   python3 -I corpus.py <longmemeval_s_cleaned.json> <ids file> <out dir> [n]   (n: a seeded sample of the ids)"""
import hashlib,json,os,random,re,sys
from datetime import datetime,timezone
when=lambda d:datetime.strptime(d[:10]+d[-5:],"%Y/%m/%d%H:%M").replace(tzinfo=timezone.utc)
team=lambda q:"q_"+re.sub(r"[^a-z0-9]+","_",q.lower()).strip("_")
def pairs(sess):
    out=[]
    for t in sess:
        if t["role"]=="user" or not out: out.append([t])
        else: out[-1].append(t)
    return out
def main(data,ids,out,n=None):
    ids=open(ids).read().split()
    D={q["question_id"]:q for q in json.load(open(data))}
    ids=[i for i in ids if not i.endswith("_abs") and any(t.get("has_answer") for s in D[i]["haystack_sessions"] for t in s)]
    if n: ids=sorted(random.Random(7).sample(ids,int(n)))
    os.makedirs(out,exist_ok=True); gold={}; c=0
    with open(out+"/episodes.jsonl","w") as f:
        for i in ids:
            q=D[i]; ev=[]; ses=set()
            for d,s,sid in zip(q["haystack_dates"],q["haystack_sessions"],q["haystack_session_ids"]):
                for j,p in enumerate(pairs(s)):
                    body="\n".join(f"{t['role']}: {t['content']}" for t in p)
                    e=hashlib.sha256(f"{i}:{sid}:{d}:{j}".encode()).hexdigest()
                    f.write(json.dumps({"episode_id":e,"source":f"chat:{sid}:{j}","occurred_at":int(when(d).timestamp()*1e6)+j,"scope":"team:"+team(i),"acl":["*"],"body":body})+"\n"); c+=1
                    if any(t.get("has_answer") for t in p): ev.append(e)
            gold[i]={"scope":"team:"+team(i),"question":q["question"],"date":when(q["question_date"]).isoformat(),"type":q["question_type"],"answer":q["answer"],"evidence":ev}
    open(out+"/facts.jsonl","w").close(); json.dump(gold,open(out+"/gold.json","w"),indent=1)
    print(len(ids),"questions",c,"exchanges ->",out)
main(*sys.argv[1:])
