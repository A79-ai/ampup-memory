#!/bin/bash
# extract_goal.sh <corpus dir> <store> <schema json>: load, set the schema on each scope, extract (two passes)
S=${BENCH_DIR:?set BENCH_DIR to the work folder (see README)}
source $S/env.sh; unset AMPUP_MEMORY_EXTRACT_GOAL_BLIND; export AMPUP_MEMORY_EXTRACT_PARALLEL=8; cd $S
c=$1; st=$2
[ -d $st ] || ./ampup-memory load $c --local $st 2>&1 | tail -1
[ -f $st/.schemas_set ] || while read sc; do ./ampup-memory schema set $sc $3 --local $st >/dev/null 2>&1; done < $c/scopes.txt
touch $st/.schemas_set; echo "schemas set"
for pass in 1 2; do while read sc; do echo -n "p$pass $sc "
  ./ampup-memory extract $sc --local $st --limit 100000 2>&1 | grep -E 'read [0-9]+ episodes|Error' | cut -c1-200
done < $c/scopes.txt; done
echo DONE
