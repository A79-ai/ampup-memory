"""ev.py <corpus> <store> <name> [ENV=V ...]: search every question on a local server, save what it returned, print retrieval metrics."""
import json,os,subprocess,sys,time,urllib.request,signal
c,store,name,*envs=sys.argv[1:]
here=os.path.dirname(os.path.abspath(__file__)); g=json.load(open(f"{here}/{c}/gold.json"))
BIN=os.environ.get("RHBIN","/Users/rahul/Documents/git_repos/ampup-memory-worktrees/recall-heldout/target/debug/ampup-memory")
env={k:v for k,v in os.environ.items() if not k.startswith(("MEMSTORE","AMPUP_MEMORY"))}
env.update(AMPUP_MEMORY_EMBED="local",AMPUP_MEMORY_LLM="off",AMPUP_MEMORY_SERVE_ANY_SCOPE="1",**dict(e.split("=",1) for e in envs))
port=int(env.pop("RHPORT","8402"))
p=subprocess.Popen(["nice",BIN,"serve","--local",f"{here}/{store}","--port",str(port)],env=env,stdout=open(f"{here}/srv-{name}.log","w"),stderr=subprocess.STDOUT)
def post(path,b):
    r=urllib.request.Request(f"http://127.0.0.1:{port}{path}",json.dumps(b).encode(),{"content-type":"application/json"})
    return json.load(urllib.request.urlopen(r,timeout=120))
try:
    for _ in range(120):
        try: urllib.request.urlopen(f"http://127.0.0.1:{port}/health",timeout=2); break
        except Exception: time.sleep(.5)
    out={}
    done=set(open(f"{here}/{store}.done").read().split())
    for q,v in g.items():
        if v["scope"] not in done: continue
        t=time.time(); r=post(f"/search?scope={v['scope']}",{"data":[[0,v["question"],50,None,None,None,{} if os.environ.get("RH_NODATE") else {"end_date":v["date"]}]]})
        a=r["data"][0][1]
        out[q]={"ms":int(1000*(time.time()-t)),"rows":[{k:x.get(k) for k in("episode_id","title","text","score","source","occurred_at")} for x in (a.get("named") or [])+a["passages"]],"partial":a.get("partial")}
finally:
    p.send_signal(signal.SIGTERM); p.wait(30)
json.dump(out,open(f"{here}/out-{name}.json","w"))
sys.argv=["m",c,name]; exec(open(f"{here}/metrics.py").read())
