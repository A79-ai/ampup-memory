# env.sh, with memstore's embeddings switched to Mem0's: text-embedding-3-small through OpenRouter (embedding key only)
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"
export AMPUP_MEMORY_EMBED=openrouter AMPUP_MEMORY_EMBED_MODEL=openai/text-embedding-3-small
export AMPUP_MEMORY_EMBED_KEY_FILE=${EMBED_KEY_FILE:?set EMBED_KEY_FILE to a file holding an OpenRouter key}
