# memstore extraction as in the Nov 24 LoCoMo build: Haiku 5.5 through the local claude -p endpoint, local embeddings
unset MEMSTORE_URL MEMSTORE_ORG AMPUP_MEMORY_URL AMPUP_MEMORY_ORG AMPUP_MEMORY_EXTRACT_GOAL_BLIND
export AMPUP_MEMORY_EXTRACT=openai AMPUP_MEMORY_EXTRACT_URL=http://127.0.0.1:18711/v1 AMPUP_MEMORY_EXTRACT_MODEL=claude-haiku-5-5
export AMPUP_MEMORY_EXTRACT_PARALLEL=8 AMPUP_MEMORY_MODEL_CACHE=${BENCH_DIR:?set BENCH_DIR to the work folder (see README)}/memstore/model-cache
