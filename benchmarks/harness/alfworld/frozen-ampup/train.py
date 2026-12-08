"""Collect 60 x 2 training attempts; no validation/test execution or test-time learning."""
import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from collections import Counter
import hashlib
import json
from pathlib import Path
import re
import subprocess
import threading
import time
import urllib.error
import urllib.request
import uuid

ROOT=Path(__file__).resolve().parent
DATA=ROOT/'data/json_2.1.1/train'
CONTAINER='memstore-alfworld-train-20261031'
MODEL='anthropic/claude-haiku-5.5'
FAMILIES=['pick_and_place_simple','look_at_obj_in_light','pick_clean_then_place_in_recep',
          'pick_heat_then_place_in_recep','pick_cool_then_place_in_recep','pick_two_obj_and_place']
PROMPT='''You control a household text environment. Complete the task using only observations returned by the environment.
Reply with one short Thought line and then exactly one Action line. The Action must be one environment command, without quotes or markdown.
Commands include: look; inventory; go to <receptacle>; open <receptacle>; close <receptacle>; take <object> from <receptacle>; move <object> to <receptacle>; examine <object or receptacle>; clean <object> with <receptacle>; heat <object> with <receptacle>; cool <object> with <receptacle>; use <object>.
To place an object in or on a receptacle, the exact command is move <object> to <receptacle>. For example: move apple 1 to countertop 1.
Use exact numbered object and receptacle names from observations. You have at most 50 actions. An action is successful only if the environment confirms it. You receive no expert plan or hidden state.
Format:
Thought: brief reasoning
Action: one command'''
WRITE_LOCK=threading.Lock()


def manifest():
    target=ROOT/'split-manifest.json'
    if target.exists():
        existing=json.loads(target.read_text())
        if existing['prompt_sha256'] != hashlib.sha256(PROMPT.encode()).hexdigest():
            raise ValueError('Prompt changed: cannot resume this run')
        for task in existing['tasks']:
            if hashlib.sha256((ROOT/task['path']).read_bytes()).hexdigest() != task['sha256']:
                raise ValueError('Game asset changed: '+task['task_id'])
        return existing
    pools={f:[] for f in FAMILIES}
    for p in sorted(DATA.rglob('game.tw-pddl')):
        task=p.with_name('traj_data.json')
        meta=json.loads(task.read_text())
        if meta['task_type'] not in pools or 'movable' in str(p) or 'Sliced' in str(p): continue
        if not json.loads(p.read_text()).get('solvable'): continue
        rel=p.relative_to(ROOT).as_posix(); group=p.parent.parent.relative_to(DATA).as_posix()
        pools[meta['task_type']].append({'path':rel,'group':group,'task_id':p.parent.relative_to(DATA).as_posix(),
            'family':meta['task_type'],'sha256':hashlib.sha256(p.read_bytes()).hexdigest()})
    selected=[]
    for f,items in pools.items():
        ordered=sorted(items,key=lambda x:hashlib.sha256(('42:'+x['task_id']).encode()).hexdigest())
        used=set(); chosen=[]
        for item in ordered:
            if item['group'] not in used:
                chosen.append(item); used.add(item['group'])
            if len(chosen)==10: break
        if len(chosen)!=10: raise ValueError('Insufficient groups: '+f)
        selected.extend(chosen)
    # Interleave families so a budget stop still produces a diverse training sample.
    selected=[selected[f*10+i] for i in range(10) for f in range(6)]
    m={'seed':42,'split':'train','eligible_counts':{f:len(v) for f,v in pools.items()},'tasks':selected,
       'attempts_per_task':2,'max_actions':50,'model':MODEL,'reasoning_effort':'medium',
       'prompt_sha256':hashlib.sha256(PROMPT.encode()).hexdigest(),'source_revision':'aaba6870f86c5be6a08a491f32a50b906227bc3e'}
    target.write_text(json.dumps(m,indent=2)); (ROOT/'agent-prompt.txt').write_text(PROMPT)
    return m


class Env:
    def __init__(self,tag):
        self.err=(ROOT/'traces'/f'{tag}.environment.log').open('a')
        self.proc=subprocess.Popen(['docker','exec','-i',CONTAINER,'python','/work/env_worker.py'],stdin=subprocess.PIPE,
             stdout=subprocess.PIPE,stderr=self.err,text=True,bufsize=1)
    def ask(self,obj):
        self.proc.stdin.write(json.dumps(obj)+'\n'); self.proc.stdin.flush()
        response=self.proc.stdout.readline()
        if not response: raise RuntimeError('Environment process ended')
        data=json.loads(response)
        if 'error' in data: raise RuntimeError(data['error'])
        return data
    def close(self):
        self.proc.stdin.close()
        try: self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired: self.proc.terminate()
        self.err.close()


def one(task,repeat,port):
    tag=hashlib.sha256((task['task_id']+':'+str(repeat)).encode()).hexdigest()[:16]
    tracefile=ROOT/'traces'/f'{tag}.json'
    if tracefile.exists():
        old=json.loads(tracefile.read_text())
        if old['status'] in ('success','failure'): return old
        raise RuntimeError('Attempt already has an unresolved infrastructure failure: '+tag)
    record={'id':tag,'task_id':task['task_id'],'family':task['family'],'repeat':repeat,'model':MODEL,
            'status':'running','steps':[],'usage_cost_usd':0,'started_at':time.time()}
    env=None
    def save(): tracefile.write_text(json.dumps(record,indent=2))
    try:
        env=Env(tag)
        state=env.ask({'op':'load','path':'/work/'+task['path']})
        record['initial_observation']=state['observation']
        record['task']=state['observation'].split('Your task is to:')[-1].strip()
        messages=[{'role':'system','content':PROMPT},{'role':'user','content':state['observation']}]
        for step in range(50):
            payload={'model':MODEL,'messages':messages,'max_tokens':4096,
                     'reasoning':{'effort':'medium'}}
            request=urllib.request.Request(f'http://127.0.0.1:{port}/v1/chat/completions',data=json.dumps(payload).encode(),
                headers={'Content-Type':'application/json','X-Run-Tag':f'{tag}/step-{step+1}'})
            with urllib.request.urlopen(request,timeout=330) as r: answer=json.load(r)
            record['usage_cost_usd']+=answer['usage']['cost']
            choice=answer['choices'][0]; content=choice['message'].get('content') or ''
            match=re.search(r'^Action:\s*(.+?)\s*$',content,re.M|re.I)
            action=match.group(1).strip().strip('`') if match else None
            stepdata={'step':step+1,'reply':content,'action':action,'usage':answer['usage'],'generation_id':answer.get('id')}
            messages.append({'role':'assistant','content':content})
            if not action or choice.get('finish_reason')=='length':
                observation='No action executed. Reply with exactly one complete Action: line containing a command.'
                stepdata.update(observation=observation,format_error=True)
            else:
                state=env.ask({'op':'step','action':action})
                observation=state['observation']; stepdata.update(state)
            record['steps'].append(stepdata); messages.append({'role':'user','content':observation}); save()
            if state['won']:
                record['status']='success';break
            if state['done']:
                record['status']='failure';break
        else: record['status']='failure'
    except Exception as exc:
        record['status']='budget_stopped' if isinstance(exc,urllib.error.HTTPError) and exc.code==402 else 'infrastructure_error'
        record['error']=f'{type(exc).__name__}: {exc}'[:500]
    finally:
        if env: env.close()
        record['ended_at']=time.time();save()
    print(json.dumps({'attempt':tag,'family':task['family'],'repeat':repeat,'status':record['status'],
        'steps':len(record['steps']),'cost_usd':round(record['usage_cost_usd'],6)}),flush=True)
    return record


def export():
    rows=[json.loads(p.read_text()) for p in sorted((ROOT/'traces').glob('*.json'))]
    valid=[r for r in rows if r['status'] in ('success','failure')]
    out=[]
    for r in valid:
        # Deterministic summaries preserve observations and do not invent causal explanations.
        entries=[]
        for s in r['steps']:
            obs=re.sub(r'\s+',' ',s['observation']).strip()
            entries.append(f"{s['step']}. {s.get('action') or '[format error]'} -> {obs[:170]}")
        recent='\n'.join(entries[-9:])
        earlier='\n'.join(entries[:4])
        failures='\n'.join(e for e in entries[:-9] if 'Nothing happens' in e or '[format error]' in e)[:450]
        summary=(f"Goal: {r['task']}\nFirst actions:\n{earlier}\nEarlier rejected actions:\n{failures}\n"
                 f"Final actions:\n{recent}\nOfficial success: {r['status']=='success'}. Total decisions: {len(entries)}.")
        summary=summary[-2900:]
        out.append({'id':str(uuid.uuid5(uuid.NAMESPACE_URL,'alfworld-training-20261031:'+r['id'])),
                    'task':r['task'],'trace':summary,'outcome':r['status'],'reward':1 if r['status']=='success' else -1,
                    'reason':'Official ALFWorld environment won flag; clean reset, at most 50 decisions.'})
    (ROOT/'training-runs.jsonl').write_text(''.join(json.dumps(r)+'\n' for r in out))
    report={'attempts':len(rows),'valid':len(valid),'successes':sum(r['status']=='success' for r in valid),
       'infrastructure_errors':sum(r['status']=='infrastructure_error' for r in rows),
       'budget_stopped':sum(r['status']=='budget_stopped' for r in rows),
       'agent_cost_usd':sum(r['usage_cost_usd'] for r in rows),
       'families':{f:dict(Counter(r['status'] for r in rows if r['family']==f)) for f in FAMILIES}}
    (ROOT/'training-summary.json').write_text(json.dumps(report,indent=2));print(json.dumps(report),flush=True)


def main():
    p=argparse.ArgumentParser();p.add_argument('--manifest-only',action='store_true');p.add_argument('--export-only',action='store_true')
    p.add_argument('--limit',type=int,default=120);p.add_argument('--workers',type=int,default=4);p.add_argument('--port',type=int,default=18973)
    args=p.parse_args();(ROOT/'traces').mkdir(exist_ok=True)
    m=manifest()
    if args.manifest_only:
        print(json.dumps({'tasks':len(m['tasks']),'eligible_counts':m['eligible_counts']}));return
    if args.export_only: export();return
    jobs=[(task,repeat) for repeat in range(2) for task in m['tasks']][:args.limit]
    with ThreadPoolExecutor(max_workers=args.workers) as pool:
        # Schedule only a bounded wave; stop further work on the first unresolved infrastructure error.
        for start in range(0,len(jobs),args.workers):
            wave=[pool.submit(one,task,repeat,args.port) for task,repeat in jobs[start:start+args.workers]]
            rows=[f.result() for f in as_completed(wave)]
            if any(r['status'] not in ('success','failure') for r in rows): break
    export()


if __name__=='__main__':main()
