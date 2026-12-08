"""Local-only OpenRouter gateway with durable reservations and an all-calls spending cap.

Only this process receives the real API key. In-flight/ambiguous calls retain their full
upper-bound reservation across restarts. No request is automatically retried.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import threading
import time
import urllib.error
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = Path(__file__).resolve().parent
PRICES = {'anthropic/claude-haiku-5.5': (0.10, 0.50), 'anthropic/claude-opus-5.5': (4.0, 20.0)}


def read_key(path):
    value = os.environ.get('OPENROUTER_API_KEY', '')
    if not value and path:
        data = Path(path).read_text().strip()
        match = re.search(r'^\s*(?:export\s+)?OPENROUTER_API_KEY\s*=\s*(.*?)\s*$', data, re.M)
        value = match.group(1).strip().strip('\"\'') if match else data if data.startswith('sk-or-') else ''
        if not value:
            # Accept a uniquely identifiable OpenRouter key under a custom dotenv name.
            candidates = re.findall(r'^\s*(?:export\s+)?[A-Za-z_][A-Za-z0-9_]*\s*=\s*[\"\']?(sk-or-[A-Za-z0-9_-]+)[\"\']?\s*(?:#.*)?$', data, re.M)
            if len(set(candidates)) == 1:
                value = candidates[0]
    if not value.startswith('sk-or-'):
        raise ValueError('No usable OpenRouter credential; supply a key file or environment variable')
    return value


def prepare(payload):
    payload = json.loads(json.dumps(payload))
    model = payload['model']
    if model not in PRICES or payload.get('stream') or payload.get('tools'):
        raise ValueError('Only approved models, non-streaming text completions are permitted')
    # Claude 5.5 endpoints expose reasoning controls, but no temperature parameter.
    # The installed memstore client otherwise adds temperature=0 to advice requests.
    payload.pop('temperature', None)
    for m in payload['messages']:
        if not isinstance(m.get('content'), str):
            raise ValueError('Only plain text messages are permitted')
    cap = 4096 if 'haiku' in model else 16384
    payload['max_tokens'] = min(int(payload.get('max_tokens', cap)), cap)
    if payload['max_tokens'] <= 0:
        raise ValueError('Invalid output token limit')
    encoded = json.dumps(payload['messages'], ensure_ascii=False).encode()
    # UTF-8 bytes plus generous framing overhead conservatively upper-bound text tokens.
    bound = len(encoded) + 256 * len(payload['messages']) + 2048
    if bound > 500000:
        raise ValueError('Request exceeds experimental input limit')
    pin, pout = PRICES[model]
    if 'haiku' in model and bound > 100000:
        pin, pout = pin * 5, pout * 5
    payload['provider'] = {'max_price': {'prompt': pin, 'completion': pout}, 'require_parameters': True}
    # Double input rate covers automatic cache writes; 10% extra covers framing uncertainty.
    reservation = (bound * pin * 2 + payload['max_tokens'] * pout) / 1000000 * 1.10
    return payload, reservation


class Ledger:
    def __init__(self, path, cap=23.0):
        self.path, self.lock = Path(path), threading.Lock()
        if self.path.exists():
            self.data = json.loads(self.path.read_text())
            if self.data['inference_cap_usd'] != cap:
                raise ValueError('Cannot change an existing run budget')
        else:
            self.data = {'authorized_total_usd':25, 'inference_cap_usd':cap, 'fee_reserve_usd':2,
                         'calls': [], 'halted': False}
            self.save()

    def save(self):
        temp = self.path.with_suffix('.tmp')
        with temp.open('w') as f:
            # Compact dumps uses Python's fast encoder. Persist the same JSON values atomically;
            # indentation was serializing every request behind increasingly slow ledger writes.
            f.write(json.dumps(self.data, separators=(',', ':')))
            f.flush()
            os.fsync(f.fileno())
        temp.replace(self.path)

    def total(self):
        return sum(c.get('charged_usd', c['reserved_usd']) for c in self.data['calls'])

    def reserve(self, model, amount, tag, digest):
        with self.lock:
            if self.data['halted'] or self.total() + amount > self.data['inference_cap_usd']:
                raise ValueError('BUDGET_STOP: request would exceed reserved spending limit')
            if tag != 'memstore-learning':
                training = sum(c.get('charged_usd', c['reserved_usd']) for c in self.data['calls']
                               if c['tag'] != 'memstore-learning')
                if training + amount > 15:
                    raise ValueError('BUDGET_STOP: training allocation exhausted; reserve remains for learning')
            item = {'id':str(uuid.uuid4()), 'model':model, 'tag':tag, 'reserved_usd':amount,
                    'request_sha256':digest, 'status':'pending', 'started_at':time.time()}
            self.data['calls'].append(item)
            self.save()
            return item['id']

    def finish(self, call_id, cost, usage, generation_id, status):
        with self.lock:
            item = next(c for c in self.data['calls'] if c['id'] == call_id)
            item.update(status=status, usage=usage, generation_id=generation_id, finished_at=time.time())
            if cost is not None:
                if not isinstance(cost, (int,float)) or not math.isfinite(cost) or cost < 0:
                    raise ValueError('Invalid usage cost')
                item['charged_usd'] = cost
                if cost > item['reserved_usd']:
                    self.data['halted'] = True
                    item['warning'] = 'Reported charge exceeded reservation; halt for review'
            self.save()

    def status(self):
        with self.lock:
            known=sum(c.get('charged_usd', 0) for c in self.data['calls'])
            held=sum(c['reserved_usd'] for c in self.data['calls'] if 'charged_usd' not in c)
            return {'calls':len(self.data['calls']), 'confirmed_usd':known, 'held_usd':held,
                    'remaining_usd':self.data['inference_cap_usd']-known-held, 'halted':self.data['halted']}


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--key-file')
    parser.add_argument('--port', type=int, default=18973)
    args=parser.parse_args()
    key=read_key(args.key_file)
    # Read-only live verification before any paid request.
    req=urllib.request.Request('https://openrouter.ai/api/v1/models',headers={'Authorization':'Bearer '+key})
    models=json.load(urllib.request.urlopen(req,timeout=60))['data']
    selected={m['id']:m for m in models if m['id'] in PRICES}
    for name,(pin,pout) in PRICES.items():
        p=selected[name]['pricing']
        if float(p['prompt'])*1e6 > pin+1e-9 or float(p['completion'])*1e6 > pout+1e-9:
            raise ValueError('Live price exceeds approved price assumptions: '+name)
    (ROOT/'model-prices.json').write_text(json.dumps(selected,indent=2))
    ledger=Ledger(ROOT/'budget-ledger.json')
    callsdir=ROOT/'model-calls'; callsdir.mkdir(exist_ok=True)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self,*args): pass
        def send(self,code,obj):
            raw=json.dumps(obj).encode()
            self.send_response(code); self.send_header('Content-Type','application/json')
            self.send_header('Content-Length',str(len(raw))); self.end_headers(); self.wfile.write(raw)
        def do_GET(self):
            self.send(200,ledger.status()) if self.path=='/status' else self.send(404,{'error':'not found'})
        def do_POST(self):
            if self.path != '/v1/chat/completions':
                return self.send(404,{'error':'not found'})
            call_id=None
            try:
                length=int(self.headers.get('Content-Length','0'))
                if length<1 or length>2000000: raise ValueError('Invalid payload size')
                body,reserve=prepare(json.loads(self.rfile.read(length)))
                raw=json.dumps(body).encode()
                tag=self.headers.get('X-Run-Tag','memstore-learning')[:160]
                call_id=ledger.reserve(body['model'],reserve,tag,hashlib.sha256(raw).hexdigest())
                (callsdir/(call_id+'.request.json')).write_bytes(raw)
                req=urllib.request.Request('https://openrouter.ai/api/v1/chat/completions',data=raw,
                    headers={'Authorization':'Bearer '+key,'Content-Type':'application/json','X-Title':'memstore-alfworld-training'})
                with urllib.request.urlopen(req,timeout=300) as response:
                    data=json.load(response)
                (callsdir/(call_id+'.response.json')).write_text(json.dumps(data))
                usage=data.get('usage',{})
                cost=usage.get('cost')
                ledger.finish(call_id,cost,usage,data.get('id'),'complete' if cost is not None else 'usage_unresolved')
                if cost is None:
                    return self.send(502,{'error':'Cost missing; upper-bound reservation retained; inspect response'})
                self.send(200,data)
            except Exception as exc:
                if call_id:
                    ledger.finish(call_id,None,{},None,'error_reserved')
                message=str(exc).replace(key,'[redacted]')
                if isinstance(exc, urllib.error.HTTPError):
                    detail=exc.read(12000).decode(errors='replace').replace(key,'[redacted]')
                    detail=re.sub(r'sk-[A-Za-z0-9_-]+','[redacted]',detail)
                    if call_id:
                        (callsdir/(call_id+'.error.json')).write_text(json.dumps({'status':exc.code,'detail':detail}))
                    message += ': '+detail[:800]
                elif call_id:
                    (callsdir/(call_id+'.error.json')).write_text(json.dumps({'error':message[:800]}))
                # Diagnostics are redacted above; never echo request headers or credentials.
                self.send(402 if 'BUDGET_STOP' in message else 502,{'error':message[:300]})

    print(json.dumps({'gateway':'ready','port':args.port,'budget':ledger.status()}),flush=True)
    ThreadingHTTPServer(('127.0.0.1',args.port),Handler).serve_forever()


if __name__=='__main__': main()
