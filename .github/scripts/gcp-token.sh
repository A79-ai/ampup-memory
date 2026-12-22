#!/usr/bin/env bash
# Prints a one-hour Google Cloud access token for <service-account>, got with this job's GitHub OIDC token through
# workload identity federation: no key is stored anywhere. The job needs `id-token: write`, and the provider's
# condition (in devragapp, pool github-actions, provider ampup-memory-release) lets only this repository's v* tags
# in. Plain curl and python3, so it runs on any runner, arm64 included.
#   .github/scripts/gcp-token.sh <provider resource name> <service-account email>
set -euo pipefail
provider=$1 sa=$2
json() { python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1"; }
oidc=$(curl -sSf -H "Authorization: bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" \
  "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=https://iam.googleapis.com/$provider" | json value)
federated=$(curl -sSf https://sts.googleapis.com/v1/token \
  --data-urlencode grant_type=urn:ietf:params:oauth:grant-type:token-exchange \
  --data-urlencode "audience=//iam.googleapis.com/$provider" \
  --data-urlencode scope=https://www.googleapis.com/auth/cloud-platform \
  --data-urlencode requested_token_type=urn:ietf:params:oauth:token-type:access_token \
  --data-urlencode subject_token_type=urn:ietf:params:oauth:token-type:jwt \
  --data-urlencode "subject_token=$oidc" | json access_token)
curl -sSf -X POST -H "Authorization: Bearer $federated" -H 'Content-Type: application/json' \
  -d '{"scope":["https://www.googleapis.com/auth/cloud-platform"]}' \
  "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/$sa:generateAccessToken" | json accessToken
