"""qa.py <corpus> <run name> [ids file]: Opus answers each question from what search returned (the rows' text, as an app
gets it), then a judge grades ten answers a call by LongMemEval's rules. Resumable; logs every call."""
import json,os,re,subprocess,sys,tempfile
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime,timezone
here=os.path.dirname(os.path.abspath(__file__)); c,name=sys.argv[1:3]
g=json.load(open(f"{here}/{c}/gold.json")); o=json.load(open(f"{here}/out-{name}.json"))
ids=open(sys.argv[3]).read().split() if len(sys.argv)>3 else list(o)
W=tempfile.mkdtemp(); log=open(f"{here}/calls.jsonl","a")
def ask(p,kind,model="claude-opus-5-5"):
    env={k:v for k,v in os.environ.items() if not k.startswith("ANTHROPIC_")}
    env.update(AMPUP_MEMORY_HOOKS="off",AMPUP_MEMORY_CAPTURE="off")
    r=subprocess.run(["claude","-p","--model",model,"--tools","","--strict-mcp-config","--setting-sources","","--system-prompt","You answer questions precisely.","--output-format","json","--no-session-persistence"],input=p,capture_output=True,text=True,cwd=W,timeout=400,env=env)
    log.write(json.dumps({"kind":kind,"run":name,"rc":r.returncode})+"\n"); log.flush()
    j=json.loads(r.stdout)
    if j.get("is_error"): raise RuntimeError(str(j)[:300])
    return j["result"]
day=lambda us:datetime.fromtimestamp(us/1e6,timezone.utc).strftime("%Y-%m-%d (%a)")
P=f"{here}/ans-{name}.json"; A=json.load(open(P)) if os.path.exists(P) else {}
def one(q):
    m="\n\n".join(f"[{i+1}] {day(x['occurred_at'])}\n{x['text']}" for i,x in enumerate(o[q]["rows"]))
    return q,ask(f"Below are excerpts of a user's past conversations with an assistant, found by a search of their memory. Answer the user's question from them. Work it out carefully (dates, counts, the newest value when something changed), and use what the excerpts say of the user for advice. If they don't hold the answer, say so. Reply with the answer in a sentence or two.\n\n{m}\n\nToday is {g[q]['date'][:10]}.\nQuestion: {g[q]['question']}","answer")
with ThreadPoolExecutor(6) as e:
    for f in [e.submit(one,q) for q in ids if q not in A]:
        try: q,a=f.result(); A[q]=a; json.dump(A,open(P,"w"))
        except Exception as x: print("answer failed",str(x)[:200])
J=f"{here}/judge-{name}.json"; V=json.load(open(J)) if os.path.exists(J) else {}
todo=[q for q in ids if q in A and q not in V]
R="""You grade a model's responses against correct answers. For each item reply on its own line as `<n>: yes` or `<n>: no`, nothing else.
yes: the response contains or is equivalent to the correct answer, or holds all the steps to it. no: it does not, or it has only part of what the answer needs.
For temporal-reasoning don't penalize off-by-one errors in a number of days, weeks or months. For knowledge-update older information beside the updated answer is fine as long as the updated answer is the one given. For single-session-preference the correct answer is a rubric: yes if the response recalls and uses the user's personal information correctly.
"""
def grade(b):
    t=ask(R+"".join(f"\n### {i+1} ({g[q]['type']})\nQuestion: {g[q]['question']}\nCorrect answer: {g[q]['answer']}\nResponse: {A[q]}\n" for i,q in enumerate(b)),"judge")
    v=dict(re.findall(r"^\W*(\d+)\W+(yes|no)",t.lower(),re.M)); return {q:v[str(i+1)]=="yes" for i,q in enumerate(b) if str(i+1) in v}
with ThreadPoolExecutor(3) as e:
    for r in e.map(grade,[todo[i:i+10] for i in range(0,len(todo),10)]): V.update(r); json.dump(V,open(J,"w"))
print(name,"right",sum(V[q] for q in ids if q in V),"of",sum(q in V for q in ids))
