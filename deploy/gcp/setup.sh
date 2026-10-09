#!/usr/bin/env bash
# The memory on GCP: BigLake Iceberg catalog on a private bucket, the engine on Cloud Run (a load
# job and a warm search service, as a dedicated service account), BigQuery remote function over
# the service, and Gemini answers via AI.GENERATE. Mirror of deploy/native (Snowflake).
#   deploy/gcp/setup.sh            # one-time setup; the image is built by deploy/gcp/README notes
set -euo pipefail
P=${GCP_PROJECT:-example-project}
R=${GCP_REGION:-us-central1}
B=${GCS_BUCKET:-memstore-corpus-example}
SA=memstore-engine@$P.iam.gserviceaccount.com
I=$R-docker.pkg.dev/$P/memstore/memstore:dev

gcloud services enable run.googleapis.com bigqueryconnection.googleapis.com aiplatform.googleapis.com --project "$P"
gcloud storage buckets create "gs://$B" --project "$P" --location "$R" --uniform-bucket-level-access --public-access-prevention || true
gcloud biglake iceberg catalogs create "$B" --project "$P" --catalog-type gcs-bucket --credential-mode end-user || true
gcloud artifacts repositories create memstore --project "$P" --location "$R" --repository-format docker || true

# The engine's own identity: objects in this bucket, and the BigLake catalog.
gcloud iam service-accounts create memstore-engine --project "$P" --display-name "memstore engine (Cloud Run)" || true
gcloud storage buckets add-iam-policy-binding "gs://$B" --member "serviceAccount:$SA" --role roles/storage.objectAdmin
gcloud projects add-iam-policy-binding "$P" --member "serviceAccount:$SA" --role roles/biglake.editor --condition=None

ENV=MEMSTORE_PLATFORM=gcp,GCP_PROJECT=$P,GCS_BUCKET=$B
# Load job: commits a corpus dir (episodes.jsonl + facts.jsonl) from gs://$B/_corpora/<name>.
#   gcloud run jobs execute memstore-load --region $R --args=load,/data/_corpora/<name>,1000 --wait
gcloud run jobs create memstore-load --project "$P" --region "$R" --image "$I" --service-account "$SA" \
  --memory 8Gi --cpu 4 --task-timeout 3600 --max-retries 0 --set-env-vars "$ENV" \
  --add-volume name=corpora,type=cloud-storage,bucket="$B",readonly=true \
  --add-volume-mount volume=corpora,mount-path=/data --args=load,/data/_corpora/sample,1000 || true
# Search service: private (IAM only), warm, index on GCS.
gcloud run deploy memstore-engine --project "$P" --region "$R" --image "$I" --service-account "$SA" \
  --no-allow-unauthenticated --args=serve,org,8080,a79 \
  --set-env-vars "$ENV,MEMSTORE_SERVE_BIND=0.0.0.0,MEMSTORE_INDEX_URI=gs://$B/_index" \
  --memory 4Gi --cpu 2 --min-instances 1 --max-instances 1 --no-cpu-throttling --quiet

# BigQuery: a connection whose service account may invoke the engine and call Vertex (Gemini).
bq mk --connection --project_id "$P" --location "$R" --connection_type CLOUD_RESOURCE memstore || true
CSA=$(bq show --connection --format=json "$P.$R.memstore" | python3 -c "import json,sys;print(json.load(sys.stdin)['cloudResource']['serviceAccountId'])")
gcloud run services add-iam-policy-binding memstore-engine --project "$P" --region "$R" --member "serviceAccount:$CSA" --role roles/run.invoker
gcloud projects add-iam-policy-binding "$P" --member "serviceAccount:$CSA" --role roles/aiplatform.user --condition=None
bq mk --dataset --location "$R" "$P:memstore_api" || true
U=$(gcloud run services describe memstore-engine --project "$P" --region "$R" --format='value(status.url)')
bq query --project_id "$P" --use_legacy_sql=false "CREATE OR REPLACE FUNCTION \`$P.memstore_api.search\`(q STRING, k INT64)
  RETURNS JSON REMOTE WITH CONNECTION \`$P.$R.memstore\` OPTIONS (endpoint = '$U/search', max_batching_rows = 50)"
# An episode's text (NULL if missing or not visible), at most max_chars, centred on `around`.
bq query --project_id "$P" --use_legacy_sql=false "CREATE OR REPLACE FUNCTION \`$P.memstore_api.episode\`(episode_id STRING, around STRING, max_chars INT64)
  RETURNS STRING REMOTE WITH CONNECTION \`$P.$R.memstore\` OPTIONS (endpoint = '$U/episode', max_batching_rows = 50)"

cat <<EOF
Ask (Gemini answers from the memory's facts and excerpts of the episodes they cite):
  WITH hits AS (SELECT q, memstore_api.search(q, 15) AS facts FROM (SELECT 'Who owns X?' AS q)),
  cited AS (
    SELECT JSON_VALUE(e) AS eid, MIN(o) AS rnk,
           ARRAY_AGG(JSON_VALUE(h.quote) IGNORE NULLS ORDER BY o LIMIT 1)[SAFE_OFFSET(0)] AS quote
    FROM hits, UNNEST(JSON_QUERY_ARRAY(facts)) AS h WITH OFFSET o, UNNEST(JSON_QUERY_ARRAY(h.source_episodes)) AS e
    GROUP BY eid ORDER BY rnk LIMIT 5),
  excerpts AS (SELECT eid, rnk, memstore_api.episode(eid, quote, 4000) AS txt FROM cited),
  sources AS (SELECT STRING_AGG(CONCAT('[episode ', LEFT(eid, 12), ']\\n', txt), '\\n\\n' ORDER BY rnk) AS s FROM excerpts)
  SELECT AI.GENERATE(CONCAT('Answer from the team memory: facts (best match first) and excerpts of the episodes ',
    'they cite. Use the excerpts for detail and reasons; cite them as [episode <id>]. If the memory does not ',
    'answer it, say unknown.\\n\\nFacts: ', TO_JSON_STRING(facts), '\\n\\nSource excerpts:\\n', IFNULL(s, ''),
    '\\n\\nQuestion: ', q), connection_id => '$R.memstore', endpoint => 'gemini-2.5-flash').result
  FROM hits, sources;
EOF
