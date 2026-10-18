output "bucket" { value = google_storage_bucket.data.name }
output "dataset" { value = var.cloud_run ? google_bigquery_dataset.api[0].dataset_id : null }
output "engine_service_account" { value = google_service_account.engine.email }
output "ingest_service_account" { value = var.cloud_run ? google_service_account.ingest[0].email : null }
output "agent_service_account" { value = var.gke ? google_service_account.agent[0].email : null }
output "nodes_service_account" { value = var.gke ? google_service_account.nodes[0].email : null }
