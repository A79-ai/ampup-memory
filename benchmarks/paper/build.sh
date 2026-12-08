#!/bin/bash
# Build the paper: numbers -> figures -> PDF -> check.
set -euo pipefail
cd "$(dirname "$0")"
python3 gen_numbers.py
uv run --no-project --with matplotlib python gen_figures.py
tectonic --keep-logs main.tex
cp main.pdf ampup-memory-outcome-learned-agent-memory.pdf
python3 check.py ampup-memory-outcome-learned-agent-memory.pdf
