"""Run Mem0's own harness (mem0ai/memory-benchmarks) against self-hosted Mem0, unchanged but for one thing.

    python3 run_mem0_oss.py <harness dir> locomo|longmemeval -- <the harness's own flags>

Mem0 ingests, extracts (Claude Haiku 5.5, set in mem0-config.yaml) and searches as it ships; the harness's own
Mem0Client is used. The one change is the same as in the memstore runs: Claude refuses Mem0's LongMemEval prompts'
<mem_thinking>/<judge_thinking> tags as reasoning extraction, so those steps are worked through in the model's own
thinking (patch_lme_prompts, imported from the memstore run's run_mem0h.py so the wording is identical).
"""
import importlib
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from run_mem0h import patch_lme_prompts  # noqa: E402


def main():
    harness, bench = sys.argv[1:3]
    rest = sys.argv[sys.argv.index("--") + 1:] if "--" in sys.argv else []
    sys.path.insert(0, harness)
    os.chdir(harness)
    R = importlib.import_module(f"benchmarks.{bench}.run")
    if bench == "longmemeval":
        patch_lme_prompts()
    sys.argv = [f"benchmarks.{bench}.run", *rest]
    R.main()


if __name__ == "__main__":
    main()
