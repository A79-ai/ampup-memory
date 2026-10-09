#!/usr/bin/env bash
# Extract facts from everything queued in memstore_api.inbox with Gemini (BigQuery AI.GENERATE),
# export the batch to the bucket and commit it with the memstore-load Cloud Run job. GCP's
# counterpart of the Snowflake app's core.ingest. Queue text with:
#   INSERT memstore_api.inbox (source, body, occurred_at) VALUES ('slack:#eng', '...', CURRENT_TIMESTAMP())
#   deploy/gcp/ingest.sh [gemini model]
set -euo pipefail
P=${GCP_PROJECT:-example-project}
R=${GCP_REGION:-us-central1}
B=${GCS_BUCKET:-memstore-corpus-example}
MODEL=${1:-gemini-2.5-flash}
[[ $MODEL =~ ^[a-z0-9][a-z0-9.-]*$ ]] || { echo "bad model name"; exit 1; }
CUTOFF=$(date -u +%Y-%m-%dT%H:%M:%S)
BATCH=batch_$(date -u +%Y%m%d%H%M%S)_$RANDOM
q() { bq query --project_id "$P" --location "$R" --use_legacy_sql=false --quiet "$@"; }

q 'CREATE TABLE IF NOT EXISTS memstore_api.inbox (source STRING, body STRING, occurred_at TIMESTAMP,
     added_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP())'
n=$(q --format=csv "SELECT COUNT(*) FROM memstore_api.inbox WHERE added_at <= '$CUTOFF'" | tail -1)
[ "$n" = 0 ] && { echo "nothing queued"; exit 0; }

q "
CREATE TEMP TABLE batch AS
SELECT TO_HEX(SHA256(body)) AS eid, ANY_VALUE(source) AS source, ANY_VALUE(body) AS body,
       UNIX_MICROS(COALESCE(MIN(occurred_at), MIN(added_at))) AS occ
FROM memstore_api.inbox WHERE added_at <= '$CUTOFF' GROUP BY 1;

CREATE TEMP TABLE replies AS
SELECT eid, body, occ, AI.GENERATE(CONCAT(
  'Extract durable facts a teammate would want remembered from this text.\n\nKinds:\n',
  '- decision: something decided or proposed, with status\n- issue: a problem, bug or risk\n',
  '- owner: who owns or is doing something\n- how_it_works: how a feature or system behaves\n',
  '- how_to_enable: how to turn something on or configure it (exact flag/setting)\n',
  '- supports: whether something is supported (yes/no + detail)\n',
  '- shipped_in / changed_in: where and when something shipped or changed\n',
  '- requested_by: who asked for something\n\nRules:\n- Only facts the text states outright. No guesses.\n',
  '- quote = an exact, verbatim span of the text (under 300 chars) supporting the fact.\n',
  '- feature = the short name of the thing the fact is about.\n\n',
  'Reply with JSON only: {\"rows\": [{\"kind\": str, \"feature\": str, \"value\": str, \"quote\": str}]}. ',
  'Return {\"rows\": []} when there is nothing.\n\nText:\n', body),
  connection_id => '$R.memstore', endpoint => '$MODEL').result AS reply
FROM batch;

CREATE TEMP TABLE facts AS
SELECT GENERATE_UUID() AS fact_id, 'org' AS scope, LOWER(TRIM(JSON_VALUE(r, '\$.feature'))) AS entity,
       JSON_VALUE(r, '\$.kind') AS predicate,
       CONCAT('(', JSON_VALUE(r, '\$.kind'), ') ', JSON_VALUE(r, '\$.value')) AS value,
       occ AS valid_from, [eid] AS source_episodes
FROM replies, UNNEST(JSON_QUERY_ARRAY(SAFE.PARSE_JSON(REGEXP_EXTRACT(reply, r'(?s)\{.*\}')), '\$.rows')) AS r
WHERE JSON_VALUE(r, '\$.kind') IN ('decision','issue','owner','how_it_works','how_to_enable','supports','shipped_in','changed_in','requested_by')
  AND NULLIF(TRIM(JSON_VALUE(r, '\$.feature')), '') IS NOT NULL
  AND STRPOS(REGEXP_REPLACE(LOWER(body), r'[^a-z0-9]+', ' '),
             TRIM(REGEXP_REPLACE(LOWER(JSON_VALUE(r, '\$.quote')), r'[^a-z0-9]+', ' '))) > 0;

EXPORT DATA OPTIONS (uri = 'gs://$B/_corpora/$BATCH/episodes-*.json', format = 'JSON', overwrite = true) AS
SELECT eid AS episode_id, source, occ AS occurred_at, 'org' AS scope, ['group:acme'] AS acl, body FROM batch;
EXPORT DATA OPTIONS (uri = 'gs://$B/_corpora/$BATCH/facts-*.json', format = 'JSON', overwrite = true) AS
SELECT * FROM facts;
SELECT (SELECT COUNT(*) FROM batch) AS episodes, (SELECT COUNT(*) FROM facts) AS facts;
"
gcloud run jobs execute memstore-load --project "$P" --region "$R" --args="load,/data/_corpora/$BATCH,1000" --wait --quiet
q "DELETE FROM memstore_api.inbox WHERE added_at <= '$CUTOFF'"
gcloud storage rm -r "gs://$B/_corpora/$BATCH" --quiet
echo "committed $BATCH"
