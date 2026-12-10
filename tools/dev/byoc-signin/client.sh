#!/usr/bin/env bash
# The client's half of check.sh, run where the person signs in: on this machine, or piped over ssh to another one
# (Git Bash on Windows). Each call is one step:
#   client.sh meta    <cli> <engine>                          the engine's sign-in metadata, as the client reads it
#   client.sh join    <cli> <engine> <config-dir> <idp-url>   `join <engine> --no-browser`, opening the URL with curl
#   client.sh mcp     <cli> <config-dir>                      one search_memory call through the plugin's MCP bridge
#   client.sh cred    <cli> <config-dir>                      the credentials file: keys, expires_at, who can read it
# <config-dir> "default" signs in where a person's client keeps its sign-in (no AMPUP_MEMORY_CONFIG_DIR).
set -u
for v in $(env | grep -oE '^(AMPUP_MEMORY|MEMSTORE)_[A-Z_]+'); do unset "$v"; done
export AMPUP_MEMORY_CLIENT_UPDATE=off
now() { local t; t=$(date +%s.%N); case $t in *N) perl -MTime::HiRes=time -e 'printf "%.3f", time' ;; *) echo "$t" ;; esac; }
config() { [ "$1" = default ] || export AMPUP_MEMORY_CONFIG_DIR="$1"; }
cred_file() {
  if [ "$1" != default ]; then echo "$1/credentials.json"
  elif [ -n "${USERPROFILE:-}" ]; then echo "$USERPROFILE/.ampup-memory/credentials.json"
  else echo "$HOME/.ampup-memory/credentials.json"; fi
}

step=$1; cli=$2; shift 2
case $step in
meta)
  curl -s "$1/.well-known/oauth-protected-resource"; echo
  ;;
join)
  engine=$1; config "$2"; idp=$3
  out=$(mktemp); start=$(now)
  "$cli" join "$engine" --no-browser > "$out" 2>&1 &
  pid=$!; url=
  for _ in $(seq 300); do
    url=$(grep -m1 -oE "$idp/authorize[^ ]*" "$out") && [ -n "$url" ] && break
    kill -0 $pid 2>/dev/null || break
    sleep 0.1
  done
  [ -n "$url" ] && curl -s -L -o /dev/null "$url"
  wait $pid; rc=$?
  echo "exit $rc after $(awk "BEGIN{printf \"%.1f\", $(now)-$start}") s"
  grep -v "$idp/authorize" "$out"; rm -f "$out"
  ;;
mcp)
  config "$1"; err=$(mktemp)
  {
    printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"byoc-signin","version":"1"}}}'
    printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"search_memory","arguments":{"query":"deploy"}}}'
    sleep "${MCP_WAIT:-6}"
  } | "$cli" mcp 2> "$err" | grep '"id":2' | cut -c1-400
  echo "--- stderr"; tail -3 "$err"; rm -f "$err"
  ;;
cred)
  f=$(cred_file "$1")
  echo "file $f"
  grep -oE '"[^"]+#[^"]+"[[:space:]]*:' "$f" | sed 's/^/key /'
  grep -oE '"expires_at"[[:space:]]*:[[:space:]]*[0-9]+' "$f" | grep -oE '[0-9]+$' | sed 's/^/expires_at /'
  if command -v icacls > /dev/null 2>&1; then icacls "$(cygpath -w "$f")" | sed 's/^/acl /'
  else ls -l "$f" | awk '{print "mode " $1}'; fi
  ;;
*) echo "unknown step $step" >&2; exit 2 ;;
esac
