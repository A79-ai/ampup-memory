#!/usr/bin/env python3
"""Goal experiment nogoal: cold start (k = 0: no runs, routed over every compiled procedure); router keys repaired.
The base arm's advice_runs.py (evals/advice/tau2-banking/ampup-nogoal-1) with this folder's runs/, served/, notes/ and routes, and the knobs in
exp.json (evals/advice/exp_runs.py, evals/advice/GOAL-EXPERIMENTS.md)."""
import os
import sys
import urllib.error

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, '../../..'))
import exp_runs  # noqa: E402

if __name__ == "__main__":
    exp_runs.main(HERE)
