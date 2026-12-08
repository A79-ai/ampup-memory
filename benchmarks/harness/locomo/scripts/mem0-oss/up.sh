#!/bin/bash
# up.sh: (re)start Mem0 OSS with the OpenRouter embedding key from the file EMBED_KEY_FILE names
cd "$(dirname "$0")/../memory-benchmarks"
EMBED_API_KEY=$(cat "${EMBED_KEY_FILE:?set EMBED_KEY_FILE to a file holding an OpenRouter key}") EMBED_BASE_URL=https://openrouter.ai/api/v1 \
  EMBED_MODEL=openai/text-embedding-3-small docker compose up -d --force-recreate mem0
