#!/bin/bash
# endpoint.sh: the claude -p endpoint on :18711 with the Claude Code token in the file CLAUDE_TOKEN_FILE names
# (`claude setup-token`; the published runs used a token of their own)
W=$(cd "$(dirname "$0")/.." && pwd)
tok=${CLAUDE_TOKEN_FILE:?set CLAUDE_TOKEN_FILE to a file holding a Claude Code token}
mkdir -p $W/logs
CLAUDE_CODE_OAUTH_TOKEN=$(cat "$tok") exec python3 -I $W/bench/claude_api.py --port 18711 --workers 40 --log $W/logs/calls.jsonl
