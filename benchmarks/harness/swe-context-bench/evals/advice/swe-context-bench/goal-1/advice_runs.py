#!/usr/bin/env python3
"""AmpUp, goal: the swe-context goal's advice (store $AMPUP_BENCH_HOME/swe/goal/swe-context). The shared
../advice_runs.py, with this folder's runs/, served/, notes/ and routes. See ../README.md.

    MEMSTORE_BIN=<memstore d449757> OPENROUTER_KEY_FILE=<OpenRouter key file> ADVICE_PORT_BASE=9540 \
      ADVICE_ARGS="--session <swe-context-history session>" \
      evals/advice/ampup_fold.sh evals/advice/swe-context-bench/goal-1 1 $AMPUP_BENCH_HOME/swe/goal/swe-context
"""
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))
import advice_runs  # noqa: E402

if __name__ == "__main__":
    advice_runs.main(HERE)
