#!/bin/bash
# rebuild_turns.sh <store> [scope...]: the per-turn build. Load locomo-corpus-turns, set goal v3-turns on each scope,
# then extract each scope in passes until a pass reads no episode, so an episode memstore defers (no answer from the
# API, counted as no try) is read again instead of staying empty. Logs kept per scope and pass.
cd "$(dirname "$0")" && source env.sh
export AMPUP_MEMORY_EXTRACT_PARALLEL=32
st=$1; shift; c=locomo-corpus-turns
[ -d $st ] || ./ampup-memory load $c --local $st 2>&1 | tail -1
[ -f $st/.schemas_set ] || while read sc; do ./ampup-memory schema set $sc goals/locomo-v3-turns.json --local $st >/dev/null 2>&1; done < $c/scopes.txt
touch $st/.schemas_set; echo "schemas set"
mkdir -p logs-$st
scopes=${@:-$(cat $c/scopes.txt)}
for sc in $scopes; do for pass in 1 2 3 4 5 6; do
  log=logs-$st/p$pass-${sc#team:}.log
  echo "p$pass $sc $(date +%T)"
  ./ampup-memory extract $sc --local $st --limit 100000 > $log 2>&1
  summary=$(grep -E 'read [0-9]+ episodes' $log); echo "  $summary"; grep -iE '^error|panicked' $log | head -3
  echo "$summary" | grep -q 'read 0 episodes' && break
done; done
echo DONE
