#!/bin/bash
# rebuild.sh <store>: the Nov 24 v2 build again (extract_goal.sh: load, schema v2 on each scope, two extract passes),
# with memstore's full output kept per scope and pass.
cd "$(dirname "$0")" && source env.sh
st=$1; c=locomo-corpus
[ -d $st ] || ./ampup-memory load $c --local $st 2>&1 | tail -1
[ -f $st/.schemas_set ] || while read sc; do ./ampup-memory schema set $sc goals/locomo-v2.json --local $st >/dev/null 2>&1; done < $c/scopes.txt
touch $st/.schemas_set; echo "schemas set"
mkdir -p logs-$st
for pass in 1 2; do while read sc; do
  echo "p$pass $sc $(date +%T) calls-from $(wc -l < ../logs/calls.jsonl)"
  ./ampup-memory extract $sc --local $st --limit 100000 > logs-$st/p$pass-${sc#team:}.log 2>&1
  grep -E 'read [0-9]+ episodes|Error|error' logs-$st/p$pass-${sc#team:}.log | cut -c1-300
done < $c/scopes.txt; done
echo DONE
