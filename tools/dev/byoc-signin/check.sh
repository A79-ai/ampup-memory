#!/usr/bin/env bash
# Sign-in to a self-hosted engine with no hosted console: a real engine and a mock OIDC provider on this machine, the
# org set up as docs/guide/customer-hosted-admin.md has the operator do it, then a person's client signing in by the
# engine's address alone. Checks who gets in and who is refused, the plugin's MCP bridge, token refresh, and that a
# disabled person is cut off at once. Exit code 0 only when every check passes. Run from anywhere:
#
#   tools/dev/byoc-signin/check.sh                 the client on this machine
#   tools/dev/byoc-signin/windows-vm.sh            the client on a throwaway Windows VM (it calls this with --ssh)
#
# --ssh <host> [--ssh-config <file>] --remote-cli <path> [--remote-bash <cmd>]: run the client's steps on <host> over
# ssh, which carries the engine's and the provider's ports there (ssh -R), so the client reaches 127.0.0.1 as here.
# --keep keeps the work directory (engine log, provider log, config dirs). BIN / CLI pick prebuilt binaries.
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../.." && pwd)
EPORT=${ENGINE_PORT:-8790}
IPORT=${IDP_PORT:-9400}
ENGINE=http://127.0.0.1:$EPORT
IDP=http://127.0.0.1:$IPORT
SSH_HOST='' SSH_CONFIG=/dev/null REMOTE_CLI='' REMOTE_BASH=bash KEEP=''
while [ $# -gt 0 ]; do
  case $1 in
  --ssh) SSH_HOST=$2; shift ;;
  --ssh-config) SSH_CONFIG=$2; shift ;;
  --remote-cli) REMOTE_CLI=$2; shift ;;
  --remote-bash) REMOTE_BASH=$2; shift ;;
  --keep) KEEP=1 ;;
  *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
  shift
done
[ -z "$SSH_HOST" ] || [ -n "$REMOTE_CLI" ] || { echo "--ssh needs --remote-cli" >&2; exit 2; }

for v in $(env | grep -oE '^(AMPUP_MEMORY|MEMSTORE)_[A-Z_]+'); do unset "$v"; done
W=$(mktemp -d "${TMPDIR:-/tmp}/byoc-signin.XXXXXX")
export AMPUP_MEMORY_CLIENT_UPDATE=off XDG_CACHE_HOME=$W/cache
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null; done
  if [ -n "$KEEP" ]; then echo "work directory: $W"; else rm -rf "$W"; fi
}
trap cleanup EXIT

if [ -z "${BIN:-}" ] || [ -z "${CLI:-}" ]; then
  (cd "$ROOT" && cargo build -q --features dylib --bin ampup-memory && cargo build -q -p memstore-client) || exit 1
fi
BIN=${BIN:-$ROOT/target/debug/ampup-memory}
CLI=${CLI:-$ROOT/target/debug/ampup-memory-client}

wait_http() { # url: until anything answers
  for _ in $(seq 150); do
    [ "$(curl -s -o /dev/null -w '%{http_code}' "$1")" != 000 ] && return 0
    sleep 0.2
  done
  echo "nothing answered at $1" >&2; return 1
}

# The provider, the engine (token identity, an operator key, a provider on this machine allowed, the provider's host
# listed for acme alone) and the operator.
echo admin > "$W/persona"
MOCK_IDP_TTL=${MOCK_IDP_TTL:-75} uv run -q --script "$HERE/mock_idp.py" "$IPORT" "$W/persona" 2> "$W/idp.log" &
pids+=($!)
mkdir -p "$W/warehouse"
AMPUP_MEMORY_CONFIG_DIR=$W/op "$BIN" keys new "$W/keys.json" --user svc:operator --admin > "$W/opkey.txt" || exit 1
AMPUP_MEMORY_PLATFORM=local AMPUP_MEMORY_WAREHOUSE=file://$W/warehouse AMPUP_MEMORY_INDEX_URI=$W/index \
  AMPUP_MEMORY_CALLER_IDENTITY=token AMPUP_MEMORY_API_KEYS=$W/keys.json AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS=1 \
  AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS="acme=127.0.0.1:$IPORT" \
  AMPUP_MEMORY_PUBLIC_URL=$ENGINE AMPUP_MEMORY_SECRET_KEY=$(openssl rand -base64 32) AMPUP_MEMORY_SERVE_BIND=127.0.0.1 \
  "$BIN" serve org "$EPORT" > "$W/engine.log" 2>&1 &
pids+=($!)
wait_http "$IDP/.well-known/openid-configuration" && wait_http "$ENGINE/" || exit 1

op() { AMPUP_MEMORY_CONFIG_DIR=$W/op HOME=$W/home-op "$BIN" "$@"; }
mkdir -p "$W/home-op"
setup() {
  op auth login --server "$ENGINE" --api-key "$(grep -m1 -oE 'msk_[A-Za-z0-9_-]+' "$W/opkey.txt")" &&
    op create-org acme --admin admin@example.com &&
    op auth setup --org acme --provider oidc --issuer "$IDP" --client-id memstore-cli --public-client &&
    op team create engineering --org acme && op team create sales --org acme &&
    op auth map-group engineering --team engineering --org acme &&
    op auth domain add example.org --team sales --org acme
}
setup > "$W/setup.log" 2>&1 || { cat "$W/setup.log"; exit 1; }

# Where the client runs: config dirs and the ssh carrying both ports there.
if [ -n "$SSH_HOST" ]; then
  ssh -F "$SSH_CONFIG" -N -o ExitOnForwardFailure=yes -R "$EPORT:127.0.0.1:$EPORT" -R "$IPORT:127.0.0.1:$IPORT" \
    "$SSH_HOST" &
  pids+=($!)
  client() { ssh -F "$SSH_CONFIG" "$SSH_HOST" "$REMOTE_BASH -s -- $1 $REMOTE_CLI ${*:2}" < "$HERE/client.sh"; }
  RDIR=${REMOTE_DIR:-C:/ampup}
  dir() { if [ "$1" = eng ]; then echo default; else echo "$RDIR/user-$1"; fi; }
  for _ in $(seq 30); do client meta "$ENGINE" 2>/dev/null | grep -q memstore_org && break; sleep 1; done
else
  client() { bash "$HERE/client.sh" "$1" "$CLI" "${@:2}"; }
  dir() { echo "$W/user-$1"; }
fi
join() { echo "$1" > "$W/persona"; client join "$ENGINE" "$(dir "$1")" "$IDP" | tr '\n' ' '; }
mcp() { client mcp "$(dir "$1")"; }
expires() { client cred "$(dir "$1")" | awk '/^expires_at/ {print $2; exit}'; }

failed=0
check() { # name, expected (grep -E), output
  if printf '%s' "$3" | grep -qE -- "$2"; then echo "pass  $1"
  else echo "FAIL  $1"; printf '%s\n' "$3" | sed 's/^/      /'; failed=1; fi
}
ok='"result":\{"content":\[\{"text"'

check "the engine names its org without ?org=" '"memstore_org":"acme"' "$(client meta "$ENGINE")"
check "a mapped group's member signs in" '^exit 0 .*Signed in as eng1@example.com' "$(join eng)"
check "a verified-domain member signs in" '^exit 0 .*Signed in as dana@example.org' "$(join dom)"
check "the org admin signs in" '^exit 0 .*Signed in as admin@example.com' "$(join admin)"
check "an outsider is refused" "^exit 1 .*isn't a member of acme" "$(join sales)"
check "the sign-in is kept under <engine>#acme" "^key \"$ENGINE#acme\"" "$(client cred "$(dir eng)")"
check "only its owner can read the sign-in" '^mode -rw-------|^acl ' "$(client cred "$(dir eng)" | grep -E '^(mode|acl)')"
if [ -n "$SSH_HOST" ]; then
  check "  ...no Everyone or Users entry on it" '^0$' "$(client cred "$(dir eng)" | grep -cE '^acl .*(Everyone|BUILTIN\\Users|Authenticated Users)')"
fi
check "the MCP bridge serves a member" "$ok" "$(mcp eng)"
check "the MCP bridge serves a domain member" "$ok" "$(mcp dom)"
check "the MCP bridge refuses the outsider's call" '"error":.*no AmpUp Memory server' "$(mcp sales)"

# The client refreshes a sign-in that ends within 60 s: wait until it does, then call.
e1=$(expires eng)
wait_s=$((e1 - 60 - $(date +%s) + 2))
[ "$wait_s" -gt 0 ] && sleep "$wait_s"
check "an expiring sign-in refreshes on the next call" "$ok" "$(mcp eng)"
e2=$(expires eng)
check "  ...and its expiry moved on" '^moved$' "$([ "${e2:-0}" -gt "${e1:-0}" ] && echo moved || echo "expires_at $e1 -> $e2")"

check "the operator disables a member" 'disabled|eng1@example.com' "$(op users disable eng1@example.com 2>&1)"
check "  ...whose still-valid token is refused at once" '401|Unauthorized|unauthori[sz]ed|disabled' "$(mcp eng | grep -vE "$ok")"
check "  ...while the admin is still served" "$ok" "$(mcp admin)"
op users enable eng1@example.com > /dev/null 2>&1
check "  ...and enabling lets them back in" "$ok" "$(mcp eng)"

# Last, as it adds a second org: the provider's host is listed for acme alone, so another org can't make it its own.
op create-org beta --admin admin@example.com > /dev/null 2>&1
check "another org can't use a provider host listed for acme alone" "403.*couldn't be read" \
  "$(op auth setup --org beta --provider oidc --issuer "$IDP" --client-id beta-cli --public-client 2>&1)"
check "  ...and the engine's log says why" "listed for other orgs' providers alone" "$(grep 'org=beta' "$W/engine.log")"

[ "$failed" = 0 ] && echo "all checks passed" || echo "some checks failed (rerun with --keep for the logs)"
exit $failed
