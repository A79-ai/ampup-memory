# The memory on GCP as one Terraform module (successor to deploy/gcp/setup.sh): a private bucket with a BigLake
# Iceberg catalog, the engine on Cloud Run (each request runs as its caller), the load and scheduled-ingest jobs,
# and the BigQuery surface (remote functions, inbox, remember, ask). Several installs can share a project: every
# name carries var.name, and nothing here is authoritative over IAM or project services.
#   terraform apply -var project=<id> -var bucket=<globally unique> -var image=<engine image>

terraform {
  required_version = ">= 1.5"
  required_providers {
    google = { source = "hashicorp/google", version = ">= 6.30" }
  }
}

variable "project" { type = string }
variable "region" {
  type    = string
  default = "us-central1"
}
variable "name" {
  description = "Prefix of every resource; the BigQuery dataset is <name with _>_api."
  type        = string
  default     = "memstore"
}
variable "bucket" {
  description = "New bucket for the Iceberg tables, episode bodies and the search index."
  type        = string
}
variable "image" {
  description = "The engine image (Artifact Registry)."
  type        = string
}
variable "audience" {
  description = "Group every caller is in: memories remembered without an ACL are shared with it."
  type        = string
  default     = "everyone"
}
variable "answer_model" {
  type    = string
  default = "gemini-2.5-flash"
}
variable "ingest_model" {
  type    = string
  default = "gemini-2.5-flash"
}
variable "ingest_minutes" {
  type    = number
  default = 15
}

locals {
  p          = var.project
  r          = var.region
  ds         = "${replace(var.name, "-", "_")}_api"
  conn       = "${var.region}.${var.name}"
  sql_vars   = { PROJECT = local.p, DATASET = local.ds, CONNECTION = local.conn, MODEL = var.answer_model }
  labels     = { "memstore-install" = var.name }
  engine_url = google_cloud_run_v2_service.engine.uri
}

# Never disabled on destroy: other workloads in the project may use them.
resource "google_project_service" "apis" {
  for_each = toset(["run", "bigquery", "bigqueryconnection", "aiplatform", "biglake", "cloudscheduler",
  "cloudidentity", "iam", "storage"])
  project            = local.p
  service            = "${each.key}.googleapis.com"
  disable_on_destroy = false
}

resource "google_storage_bucket" "data" {
  project                     = local.p
  name                        = var.bucket
  location                    = local.r
  uniform_bucket_level_access = true
  public_access_prevention    = "enforced"
  labels                      = local.labels
  force_destroy               = true # ponytail: test installs; a customer install should set false
  depends_on                  = [google_project_service.apis]
}

resource "google_biglake_iceberg_catalog" "catalog" {
  project      = local.p
  name         = google_storage_bucket.data.name
  catalog_type = "CATALOG_TYPE_GCS_BUCKET"
  # The engine reads and writes the bucket as its own service account (no vended credentials).
  credential_mode = "CREDENTIAL_MODE_END_USER"
}

# --- identities -------------------------------------------------------------------------------------------------

resource "google_service_account" "engine" {
  project      = local.p
  account_id   = "${var.name}-engine"
  display_name = "memstore engine (${var.name})"
  depends_on   = [google_project_service.apis]
}

resource "google_service_account" "ingest" {
  project      = local.p
  account_id   = "${var.name}-ingest"
  display_name = "memstore scheduled ingest (${var.name})"
  depends_on   = [google_project_service.apis]
}

resource "google_storage_bucket_iam_member" "data" {
  for_each = { engine = google_service_account.engine.email, ingest = google_service_account.ingest.email }
  bucket   = google_storage_bucket.data.name
  role     = "roles/storage.objectAdmin"
  member   = "serviceAccount:${each.value}"
}

resource "google_project_iam_member" "engine" {
  for_each = toset(["roles/biglake.editor", "roles/bigquery.jobUser", "roles/aiplatform.user"])
  project  = local.p
  role     = each.key
  member   = "serviceAccount:${google_service_account.engine.email}"
}

resource "google_project_iam_member" "ingest" {
  project = local.p
  role    = "roles/bigquery.jobUser"
  member  = "serviceAccount:${google_service_account.ingest.email}"
}

# --- BigQuery ---------------------------------------------------------------------------------------------------

resource "google_bigquery_connection" "conn" {
  project       = local.p
  location      = local.r
  connection_id = var.name
  cloud_resource {}
  depends_on = [google_project_service.apis]
}

resource "google_project_iam_member" "conn_vertex" {
  project = local.p
  role    = "roles/aiplatform.user"
  member  = "serviceAccount:${google_bigquery_connection.conn.cloud_resource[0].service_account_id}"
}

# ingest calls Gemini through it; the engine calls its own _whoami through it.
resource "google_bigquery_connection_iam_member" "users" {
  for_each      = { engine = google_service_account.engine.email, ingest = google_service_account.ingest.email }
  project       = local.p
  location      = local.r
  connection_id = google_bigquery_connection.conn.connection_id
  role          = "roles/bigquery.connectionUser"
  member        = "serviceAccount:${each.value}"
}

resource "google_bigquery_dataset" "api" {
  project    = local.p
  dataset_id = local.ds
  location   = local.r
  labels     = local.labels
  # ponytail: test installs; a customer install should keep its inbox on destroy
  delete_contents_on_destroy = true
}

resource "google_bigquery_dataset_iam_member" "data" {
  for_each   = { engine = google_service_account.engine.email, ingest = google_service_account.ingest.email }
  project    = local.p
  dataset_id = google_bigquery_dataset.api.dataset_id
  role       = "roles/bigquery.dataEditor"
  member     = "serviceAccount:${each.value}"
}

resource "google_bigquery_routine" "search" {
  project         = local.p
  dataset_id      = google_bigquery_dataset.api.dataset_id
  routine_id      = "search"
  routine_type    = "SCALAR_FUNCTION"
  definition_body = ""
  return_type     = jsonencode({ typeKind = "JSON" })
  arguments {
    name      = "q"
    data_type = jsonencode({ typeKind = "STRING" })
  }
  arguments {
    name      = "k"
    data_type = jsonencode({ typeKind = "INT64" })
  }
  remote_function_options {
    endpoint          = "${local.engine_url}/search"
    connection        = google_bigquery_connection.conn.id
    max_batching_rows = "50"
  }
}

resource "google_bigquery_routine" "episode" {
  project         = local.p
  dataset_id      = google_bigquery_dataset.api.dataset_id
  routine_id      = "episode"
  routine_type    = "SCALAR_FUNCTION"
  definition_body = ""
  return_type     = jsonencode({ typeKind = "STRING" })
  arguments {
    name      = "episode_id"
    data_type = jsonencode({ typeKind = "STRING" })
  }
  arguments {
    name      = "around"
    data_type = jsonencode({ typeKind = "STRING" })
  }
  arguments {
    name      = "max_chars"
    data_type = jsonencode({ typeKind = "INT64" })
  }
  remote_function_options {
    endpoint          = "${local.engine_url}/episode"
    connection        = google_bigquery_connection.conn.id
    max_batching_rows = "50"
  }
}

# The engine calls this once at start, with a nonce only it knows, to learn BigQuery's caller id.
resource "google_bigquery_routine" "whoami" {
  project         = local.p
  dataset_id      = google_bigquery_dataset.api.dataset_id
  routine_id      = "_whoami"
  routine_type    = "SCALAR_FUNCTION"
  definition_body = ""
  return_type     = jsonencode({ typeKind = "STRING" })
  arguments {
    name      = "nonce"
    data_type = jsonencode({ typeKind = "STRING" })
  }
  remote_function_options {
    endpoint   = "${local.engine_url}/whoami"
    connection = google_bigquery_connection.conn.id
  }
}

# inbox, remember() and ask(): the same files setup.sh used, run as DDL jobs (a new job when a file changes).
resource "google_bigquery_job" "sql" {
  for_each = { for f in ["inbox", "remember", "ask"] : f => templatefile("${path.module}/../sql/${f}.sql", local.sql_vars) }
  project  = local.p
  location = local.r
  job_id   = "${local.ds}_${each.key}_${substr(sha256(each.value), 0, 12)}"
  labels   = local.labels
  query {
    query              = each.value
    use_legacy_sql     = false
    create_disposition = ""
    write_disposition  = ""
  }
  depends_on = [google_bigquery_routine.search, google_bigquery_routine.episode]
}

# --- engine -----------------------------------------------------------------------------------------------------

resource "google_cloud_run_v2_service" "engine" {
  project             = local.p
  name                = "${var.name}-engine"
  location            = local.r
  labels              = local.labels
  deletion_protection = false
  template {
    service_account = google_service_account.engine.email
    scaling {
      min_instance_count = 1
      max_instance_count = 1
    }
    containers {
      image = var.image
      args  = ["serve", "org", "8080", var.audience]
      resources {
        limits            = { cpu = "2", memory = "4Gi" }
        cpu_idle          = false
        startup_cpu_boost = true
      }
      dynamic "env" {
        for_each = {
          MEMSTORE_PLATFORM        = "gcp"
          GCP_PROJECT              = local.p
          GCP_REGION               = local.r
          GCS_BUCKET               = google_storage_bucket.data.name
          MEMSTORE_SERVE_BIND      = "0.0.0.0"
          MEMSTORE_INDEX_URI       = "gs://${google_storage_bucket.data.name}/_index"
          MEMSTORE_CALLER_IDENTITY = "google"
          MEMSTORE_WHOAMI_FUNCTION = "${local.p}.${local.ds}._whoami"
          MEMSTORE_INBOX_TABLE     = "${local.p}.${local.ds}.inbox"
          MEMSTORE_ANSWER_MODEL    = var.answer_model
        }
        content {
          name  = env.key
          value = env.value
        }
      }
    }
  }
  depends_on = [google_biglake_iceberg_catalog.catalog, google_storage_bucket_iam_member.data, google_project_iam_member.engine]
}

# Callers: BigQuery's connection (for SQL); people and agents are granted run.invoker by the customer.
resource "google_cloud_run_v2_service_iam_member" "bigquery" {
  project  = local.p
  location = local.r
  name     = google_cloud_run_v2_service.engine.name
  role     = "roles/run.invoker"
  member   = "serviceAccount:${google_bigquery_connection.conn.cloud_resource[0].service_account_id}"
}

# The engine believes Cloud Run-verified tokens only after reading its own service and IAM policy.
resource "google_cloud_run_v2_service_iam_member" "engine_self" {
  project  = local.p
  location = local.r
  name     = google_cloud_run_v2_service.engine.name
  role     = "roles/run.viewer"
  member   = "serviceAccount:${google_service_account.engine.email}"
}

# --- load and scheduled ingest ----------------------------------------------------------------------------------

resource "google_cloud_run_v2_job" "load" {
  project             = local.p
  name                = "${var.name}-load"
  location            = local.r
  labels              = local.labels
  deletion_protection = false
  template {
    template {
      service_account = google_service_account.engine.email
      timeout         = "3600s"
      max_retries     = 0
      volumes {
        name = "corpora"
        gcs {
          bucket    = google_storage_bucket.data.name
          read_only = true
        }
      }
      containers {
        image = var.image
        args  = ["load", "/data/_corpora/none", "1000"] # each run overrides the corpus dir
        resources {
          limits = { cpu = "4", memory = "8Gi" }
        }
        volume_mounts {
          name       = "corpora"
          mount_path = "/data"
        }
        dynamic "env" {
          for_each = { MEMSTORE_PLATFORM = "gcp", GCP_PROJECT = local.p, GCS_BUCKET = google_storage_bucket.data.name }
          content {
            name  = env.key
            value = env.value
          }
        }
      }
    }
  }
}

resource "google_storage_bucket_object" "ingest_sh" {
  bucket = google_storage_bucket.data.name
  name   = "_bin/ingest.sh"
  source = "${path.module}/../ingest.sh"
}

resource "google_cloud_run_v2_job" "ingest" {
  project             = local.p
  name                = "${var.name}-ingest"
  location            = local.r
  labels              = local.labels
  deletion_protection = false
  template {
    template {
      service_account = google_service_account.ingest.email
      timeout         = "3600s"
      max_retries     = 0
      volumes {
        name = "bin"
        gcs {
          bucket    = google_storage_bucket.data.name
          read_only = true
        }
      }
      containers {
        image   = "gcr.io/google.com/cloudsdktool/google-cloud-cli:slim"
        command = ["bash"]
        args    = ["/mnt/_bin/ingest.sh", var.ingest_model]
        resources {
          limits = { cpu = "1", memory = "1Gi" }
        }
        volume_mounts {
          name       = "bin"
          mount_path = "/mnt"
        }
        dynamic "env" {
          for_each = {
            GCP_PROJECT          = local.p
            GCP_REGION           = local.r
            GCS_BUCKET           = google_storage_bucket.data.name
            MEMSTORE_DATASET     = local.ds
            MEMSTORE_CONNECTION  = local.conn
            MEMSTORE_LOAD_JOB    = google_cloud_run_v2_job.load.name
            MEMSTORE_DEFAULT_ACL = "group:${var.audience}"
          }
          content {
            name  = env.key
            value = env.value
          }
        }
      }
    }
  }
  depends_on = [google_storage_bucket_object.ingest_sh]
}

# Runs memstore-load with per-batch args (runWithOverrides), and is itself run by the scheduler.
resource "google_cloud_run_v2_job_iam_member" "ingest_runs_load" {
  project  = local.p
  location = local.r
  name     = google_cloud_run_v2_job.load.name
  role     = "roles/run.developer"
  member   = "serviceAccount:${google_service_account.ingest.email}"
}

resource "google_cloud_run_v2_job_iam_member" "scheduler_runs_ingest" {
  project  = local.p
  location = local.r
  name     = google_cloud_run_v2_job.ingest.name
  role     = "roles/run.invoker"
  member   = "serviceAccount:${google_service_account.ingest.email}"
}

resource "google_cloud_scheduler_job" "ingest" {
  project  = local.p
  region   = local.r
  name     = "${var.name}-ingest"
  schedule = "*/${var.ingest_minutes} * * * *"
  http_target {
    http_method = "POST"
    uri         = "https://run.googleapis.com/v2/projects/${local.p}/locations/${local.r}/jobs/${google_cloud_run_v2_job.ingest.name}:run"
    oauth_token {
      service_account_email = google_service_account.ingest.email
    }
  }
}

output "engine_url" { value = local.engine_url }
output "mcp" { value = "${local.engine_url}/mcp (ID token of a principal holding roles/run.invoker on ${google_cloud_run_v2_service.engine.name})" }
output "sql" {
  value = <<-EOT
    CALL ${local.ds}.remember('slack:#eng', 'We decided ...', NULL, ['group:${var.audience}']);
    CALL ${local.ds}.ask('Who owns X?', TRUE);
    SELECT ${local.ds}.search('who owns X', 10);
  EOT
}
