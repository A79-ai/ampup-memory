#!/bin/zsh
# Sonnet 5.5's practice runs: plain SQL on the 660 learning questions (advice-haiku-held's sets.json `learn`), through
# evals/claude_shim.py on port 18750 (4 workers, --stop-at 0.8, medium effort), as sonnet-sub-held ran the held set.
set -e
cd ${0:A:h:h:h:h:h}
# the eval directory `python3 -m evals.adapters.crmarena.dataset fetch` writes (the published run read an internal copy)
export CRM_DS=${CRM_DS:-$HOME/data/crmarena}; CRM_DB=${CRM_DB:-$CRM_DS/crmarenapro_b2b_data.db}
R=results/crmarena-pro/sonnet-sub-advice-held/raw
IDX=$(python3 -c "import json;print(','.join(json.load(open('$R/sets.json'))['learn']))")
export CRM_API_URL=http://127.0.0.1:18750/api/v1/chat/completions OPENROUTER_API_KEY=no-key-claude-shim
python3 -m evals.adapters.crmarena.advice_sql $CRM_DS $CRM_DB \
  $R/sql_learn.jsonl --idx "$IDX" --model anthropic/claude-sonnet-5.5 --conc 4 --trace $R/sql_learn_trace.jsonl
python3 -c "
import json; r=[json.loads(l) for l in open('$R/sql_learn.jsonl')]
print('learn', len(r), 'rows,', sum(1 for x in r if x['err']), 'errors,', round(100*sum(x['ok'] for x in r)/len(r), 1), '% ok,',
      round(sum(x['cost'] for x in r)/len(r), 4), 'USD per question')"
