#!/bin/bash
# serve.sh <store dir> <port>: one any-scope local server
S=${BENCH_DIR:?set BENCH_DIR to the work folder (see README)}
source $S/env.sh; unset AMPUP_MEMORY_EXTRACT_GOAL_BLIND; export AMPUP_MEMORY_SERVE_ANY_SCOPE=1 AMPUP_MEMORY_EXTRACT=off
cd $S && exec ./ampup-memory serve org $2 local --local $1
