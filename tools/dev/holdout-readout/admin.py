"""Read-only /admin helper. The org is HOLDOUT_READOUT_ORG (default ampup); the engine is AMPUP_MEMORY_URL, else the
one the client's credentials (~/.ampup-memory/credentials.json) hold a sign-in to that org for. Credentials are read
on first call, not at import."""
import json, os, sys, urllib.request
ORG = os.environ.get('HOLDOUT_READOUT_ORG', 'ampup')
READ_ONLY_OPS = {'activity', 'conversation', 'savings', 'lessons', 'browse', 'notes', 'keep', 'kept', 'shared', 'facts', 'people', 'show'}
_cred = None
_base = None


def creds():
    global _cred, _base
    if _cred is None:
        allc = json.load(open(os.path.expanduser('~/.ampup-memory/credentials.json')))
        base = os.environ.get('AMPUP_MEMORY_URL')
        keys = [k for k in allc if k.endswith('#' + ORG) and (not base or k == base.rstrip('/') + '#' + ORG)]
        if len(keys) != 1:
            sys.exit(f'set AMPUP_MEMORY_URL: credentials for org {ORG} on {len(keys)} engines ({", ".join(k.split("#")[0] for k in keys) or "none"})')
        _base, _cred = keys[0].split('#')[0], allc[keys[0]]
    return _base, _cred


def tok():
    c = creds()[1]
    return c.get('token') or c.get('access_token') or c.get('key') or c


def admin(body, path='/admin', timeout=300):
    body = dict(body); body.setdefault('org', ORG)
    if body.get('op') not in READ_ONLY_OPS:
        raise ValueError(f"op {body.get('op')!r} not in the read-only allowlist {sorted(READ_ONLY_OPS)}")
    base = creds()[0]
    req = urllib.request.Request(base + path, data=json.dumps(body).encode(), headers={
        'content-type': 'application/json', 'authorization': 'Bearer ' + tok(), 'x-memstore-org': ORG,
        'user-agent': 'curl/8.7.1'})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


if __name__ == '__main__':
    print(json.dumps(admin(json.loads(sys.argv[1])), indent=1)[:int(sys.argv[2]) if len(sys.argv) > 2 else 4000])
