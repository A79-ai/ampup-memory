# BYOC on GCP: the vendor builds memstore's VPC, its GKE cluster (or Cloud Run services) and runs the engine in
# them, in the customer's project, as a management service account this module creates. The customer applies
# this module once; the vendor never holds a permission to change it. See README.md and docs/privileges.md.

data "google_project" "this" {
  project_id = var.project
}

# The customer enables the APIs, so the vendor needs no serviceusage permission. Never disabled on destroy.
resource "google_project_service" "apis" {
  for_each = toset(concat(
    ["iam", "iamcredentials", "storage", "biglake", "aiplatform", "secretmanager", "compute"],
    var.gke ? ["container"] : [],
    var.cloud_run ? ["run", "bigquery", "bigqueryconnection", "cloudscheduler"] : [],
  ))
  project            = var.project
  service            = "${each.key}.googleapis.com"
  disable_on_destroy = false
}

module "runtime" {
  source = "../modules/runtime"

  project                             = var.project
  project_number                      = data.google_project.this.number
  region                              = var.region
  name                                = var.name
  bucket                              = var.bucket
  bucket_versioning                   = var.bucket_versioning
  secret_prefix                       = var.secret_prefix
  gke                                 = var.gke
  cloud_run                           = var.cloud_run
  k8s_namespace                       = var.k8s_namespace
  engine_k8s_service_account          = var.engine_k8s_service_account
  agent_k8s_service_account           = var.agent_k8s_service_account
  gke_workload_identity_ready         = var.gke_workload_identity_ready
  bigquery_connection_service_account = var.bigquery_connection_service_account

  depends_on = [google_project_service.apis]
}

module "vendor" {
  source = "../modules/vendor"

  project                = var.project
  project_number         = data.google_project.this.number
  region                 = var.region
  name                   = var.name
  vendor_principal       = var.vendor_principal
  vendor_access_enabled  = var.vendor_access_enabled
  gke                    = var.gke
  cloud_run              = var.cloud_run
  secret_prefix          = var.secret_prefix
  bucket                 = module.runtime.bucket
  dataset                = module.runtime.dataset
  engine_service_account = module.runtime.engine_service_account
  ingest_service_account = module.runtime.ingest_service_account
  nodes_service_account  = module.runtime.nodes_service_account

  create_network = true

  depends_on = [google_project_service.apis]
}
