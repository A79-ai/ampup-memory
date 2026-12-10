#!/usr/bin/env bash
# Set (or clear) the model an org learns advice, routes get_advice, or judges runs with.
# Needs the OPERATOR key: org admins and the provisioner key are refused (a model spends the platform's budget).
#
#   MEMSTORE_URL=https://... MEMSTORE_OPERATOR_KEY=... tools/dev/set-org-model.sh ORG [ROLE] [MODEL]
#
# ROLE  advice (default) | route | judge | extract | compile | aip
# MODEL defaults to Opus, the server's own learning default; pass anthropic/claude-haiku-5.5 explicitly to
#       use Haiku, or '' to go back to the server's model. Prints what it will send; DRY_RUN=1 sends nothing.
set -euo pipefail
org=${1:?usage: set-org-model.sh ORG [ROLE] [MODEL]}
role=${2:-advice}
model=${3-anthropic/claude-opus-5.5}
: "${MEMSTORE_URL:?set MEMSTORE_URL}" "${MEMSTORE_OPERATOR_KEY:?set MEMSTORE_OPERATOR_KEY}"
case $role in
  advice) field=advice_model ;; route) field=advice_route_model ;; judge) field=judge_model ;;
  extract) field=extract_model ;; compile) field=compile_model ;; aip) field=aip_model ;;
  *) echo "unknown role: $role" >&2; exit 2 ;;
esac
body=$(jq -n --arg org "$org" --arg f "$field" --arg m "$model" \
  '{op:"set_settings", org:$org, settings:{($f):$m}}')
echo "POST ${MEMSTORE_URL%/}/admin  $body"
[ "${DRY_RUN:-}" = 1 ] && exit 0
curl -fsS -X POST "${MEMSTORE_URL%/}/admin" \
  -H "Authorization: Bearer $MEMSTORE_OPERATOR_KEY" -H 'Content-Type: application/json' -d "$body"
echo
