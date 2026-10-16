# memstore on GCP

Two Terraform modules:

| Module | For | Engine | Extraction | Cost |
| --- | --- | --- | --- | --- |
| [`trial/`](trial) | a developer trying memstore | Cloud Run, scales to zero, 1 vCPU / 2 GiB | in-process, Claude Haiku 5.5 | ~$1–3 a month at light use, plus ~$0.30–0.70 once for 1,000 episodes |
| [`terraform/`](terraform) | production | Cloud Run, always on, 2 vCPU / 4 GiB, plus BigQuery remote functions and scheduled ingest | BigQuery `AI.GENERATE` (Gemini) | ~$111 a month before model use |

## A trial, step by step

You need a GCP project you may create resources in, an engine image, and an Anthropic API key. In Cloud Shell or
any terminal with `gcloud` and `terraform`:

```bash
P=<project>; R=us-central1
gcloud config set project $P

# 1. The Anthropic key, in Secret Manager (the engine reads it; it is never in Terraform state).
gcloud services enable secretmanager.googleapis.com
printf %s "$ANTHROPIC_API_KEY" | gcloud secrets create memstore-anthropic --data-file=-

# 2. The trial: a bucket and catalog, one engine that scales to zero, at most 1,000 episodes, ending in 30 days.
cd deploy/gcp/trial
terraform init
terraform apply -var project=$P -var bucket=$P-memstore-trial -var image=<engine image> \
  -var anthropic_key_secret=memstore-anthropic -var expires=$(date -v+30d +%F 2>/dev/null || date -d +30days +%F)

gcloud secrets create memstore-deployment --data-file=./deployment.json && rm ./deployment.json
terraform apply ... -var deployment_credential_secret=memstore-deployment   # the same -var flags as step 2

# 4. Connect an agent: the engine is private; callers need roles/run.invoker on it.
terraform output mcp
```

What the trial is and isn't:

- **Scales to zero.** The first request after an idle spell takes 5–15 s while the search index and embedding model
  load. An instance stays up about 15 minutes after the last request, with CPU on, so extraction finishes; you are
  billed only while one is up.
- **Capped at 1,000 episodes** (`MEMSTORE_MAX_EPISODES`). Past that, writes are refused with a 403, and reads and
  search go on.
- **Extraction uses Claude Haiku 5.5** (`MEMSTORE_EXTRACT=anthropic`): about $0.30–0.70 for 1,000 episodes.
  A trial has no goal, so it extracts every episode goal-blind (`MEMSTORE_EXTRACT_GOAL_BLIND=1`); memstore's
  default is to extract only for an active goal.
  `ask_memory` is off until the answer model can be Haiku too; `search_memory` works.
- **Labelled `memstore-trial=true`** and `memstore-expires=<date>`: `gcloud run services list --filter
  labels.memstore-trial=true` finds trials. Nothing deletes one on its own yet. To end it:
  `terraform destroy`, which also deletes the bucket and its data.
- **Leaves out the production module's BigQuery surface** (remote functions, inbox, scheduled ingest).
