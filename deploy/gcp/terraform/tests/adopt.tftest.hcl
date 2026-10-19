# Plans the module offline against a mock provider (nothing is read or created): with the customer's own bucket and
# dataset (deploy/iam's outputs) it makes neither, and checks both. Run: terraform init -backend=false && terraform test

mock_provider "google" {}

variables {
  project = "example-project"
  image   = "us-docker.pkg.dev/vendor/memstore/engine:1.0.0"
}

run "creates_the_bucket_and_dataset_when_given_none" {
  command = plan

  variables {
    bucket = "example-memstore-data"
  }

  assert {
    condition     = length(google_storage_bucket.data) == 1 && length(google_bigquery_dataset.api) == 1
    error_message = "without existing_bucket and existing_dataset the module makes both"
  }
  assert {
    condition     = google_bigquery_dataset.api[0].dataset_id == "memstore_api"
    error_message = "the dataset made here is <name>_api, as deploy/iam names it"
  }
}

run "adopts_the_customers_bucket_and_dataset" {
  command = plan

  variables {
    existing_bucket  = "acme-memstore-memory"
    existing_dataset = "acme_api"
  }

  override_data {
    target = data.google_storage_bucket.existing[0]
    values = { name = "acme-memstore-memory", uniform_bucket_level_access = true, public_access_prevention = "enforced" }
  }
  override_data {
    target = data.google_bigquery_dataset.existing[0]
    values = { dataset_id = "acme_api", location = "US-CENTRAL1" }
  }

  assert {
    condition     = length(google_storage_bucket.data) == 0 && length(google_bigquery_dataset.api) == 0
    error_message = "the customer's bucket and dataset must never be created here"
  }
  assert {
    condition     = google_biglake_iceberg_catalog.catalog.name == "acme-memstore-memory"
    error_message = "the catalog is over the customer's bucket"
  }
  assert {
    condition     = google_bigquery_routine.search.dataset_id == "acme_api" && google_bigquery_routine.whoami.dataset_id == "acme_api"
    error_message = "the routines go in the customer's dataset"
  }
  assert {
    condition     = google_storage_bucket_object.ingest_sh.bucket == "acme-memstore-memory"
    error_message = "the ingest script goes under _bin/ of the customer's bucket"
  }
}

run "a_public_customer_bucket_is_refused" {
  command = plan

  variables {
    existing_bucket  = "acme-memstore-memory"
    existing_dataset = "acme_api"
  }

  override_data {
    target = data.google_storage_bucket.existing[0]
    values = { name = "acme-memstore-memory", uniform_bucket_level_access = true, public_access_prevention = "inherited" }
  }
  override_data {
    target = data.google_bigquery_dataset.existing[0]
    values = { dataset_id = "acme_api", location = "us-central1" }
  }

  expect_failures = [data.google_storage_bucket.existing[0]]
}

run "a_customer_dataset_in_another_region_is_refused" {
  command = plan

  variables {
    existing_bucket  = "acme-memstore-memory"
    existing_dataset = "acme_api"
  }

  override_data {
    target = data.google_storage_bucket.existing[0]
    values = { name = "acme-memstore-memory", uniform_bucket_level_access = true, public_access_prevention = "enforced" }
  }
  override_data {
    target = data.google_bigquery_dataset.existing[0]
    values = { dataset_id = "acme_api", location = "EU" }
  }

  expect_failures = [data.google_bigquery_dataset.existing[0]]
}

run "the_bucket_must_be_named_once" {
  command = plan

  variables {
    bucket          = "example-memstore-data"
    existing_bucket = "acme-memstore-memory"
  }

  override_data {
    target = data.google_storage_bucket.existing[0]
    values = { name = "acme-memstore-memory", uniform_bucket_level_access = true, public_access_prevention = "enforced" }
  }

  expect_failures = [terraform_data.bucket_named]
}

# --- with the IAM template's accounts too: the vendor role alone ------------------------------------------------

# deploy/iam's terraform_vars, for a template applied with name = acme.
run "with_the_templates_accounts_no_api_account_or_grant_is_made" {
  command = apply # against the mock provider: nothing real is created

  variables {
    name               = "acme"
    existing_bucket    = "acme-memstore-memory"
    existing_dataset   = "acme_api"
    existing_engine_sa = "acme-engine@example-project.iam.gserviceaccount.com"
    existing_ingest_sa = "acme-ingest@example-project.iam.gserviceaccount.com"
  }

  override_data {
    target = data.google_storage_bucket.existing[0]
    values = { name = "acme-memstore-memory", uniform_bucket_level_access = true, public_access_prevention = "enforced" }
  }
  override_data {
    target = data.google_bigquery_dataset.existing[0]
    values = { dataset_id = "acme_api", location = "us-central1" }
  }
  override_data {
    target = data.google_service_account.engine[0]
    values = { email = "acme-engine@example-project.iam.gserviceaccount.com" }
  }
  override_data {
    target = data.google_service_account.ingest[0]
    values = { email = "acme-ingest@example-project.iam.gserviceaccount.com" }
  }
  override_resource {
    target = google_bigquery_connection.conn
    values = { cloud_resource = { service_account_id = "bqcx-1-abcd@gcp-sa-bigquery-condel.iam.gserviceaccount.com" } }
  }

  # The template's second apply hasn't happened (the mock policy names nobody): a warning, not a failure.
  expect_failures = [check.template_grants]

  assert {
    condition     = length(google_project_service.apis) == 0
    error_message = "the template enabled the APIs: none is enabled here"
  }
  assert {
    condition     = length(google_service_account.engine) == 0 && length(google_service_account.ingest) == 0
    error_message = "the template's accounts are used, never created"
  }
  assert {
    condition = (
      length(google_storage_bucket_iam_member.data) + length(google_project_iam_member.engine) +
      length(google_project_iam_member.ingest) + length(google_project_iam_member.conn_vertex) +
      length(google_bigquery_connection_iam_member.users) + length(google_bigquery_dataset_iam_member.data) +
      length(google_cloud_run_v2_service_iam_member.bigquery) + length(google_cloud_run_v2_service_iam_member.engine_self) +
      length(google_cloud_run_v2_job_iam_member.ingest_runs_load) + length(google_cloud_run_v2_job_iam_member.scheduler_runs_ingest)
    ) == 0
    error_message = "no grant is made here: the template made them"
  }
  assert {
    condition = (
      google_cloud_run_v2_service.engine.template[0].service_account == "acme-engine@example-project.iam.gserviceaccount.com" &&
      google_cloud_run_v2_job.load.template[0].template[0].service_account == "acme-engine@example-project.iam.gserviceaccount.com" &&
      google_cloud_run_v2_job.ingest.template[0].template[0].service_account == "acme-ingest@example-project.iam.gserviceaccount.com" &&
      google_cloud_scheduler_job.ingest.http_target[0].oauth_token[0].service_account_email == "acme-ingest@example-project.iam.gserviceaccount.com"
    )
    error_message = "the engine, the jobs and the scheduler run as the template's accounts"
  }
  assert {
    condition     = google_cloud_run_v2_service.engine.name == "acme-engine" && google_cloud_run_v2_job.load.name == "acme-load" && google_cloud_run_v2_job.ingest.name == "acme-ingest"
    error_message = "the names the template's Cloud Run grants are made on"
  }
  assert {
    condition     = output.template_next == "-var cloud_run_deployed=true -var bigquery_connection_service_account=bqcx-1-abcd@gcp-sa-bigquery-condel.iam.gserviceaccount.com"
    error_message = "the module says what the template's second apply adds"
  }
}

# Once the customer has applied the template again (cloud_run_deployed, the connection's account), the check is quiet.
run "the_check_is_quiet_once_the_template_has_granted_on_the_engine" {
  command = apply

  variables {
    name               = "acme"
    existing_bucket    = "acme-memstore-memory"
    existing_dataset   = "acme_api"
    existing_engine_sa = "acme-engine@example-project.iam.gserviceaccount.com"
    existing_ingest_sa = "acme-ingest@example-project.iam.gserviceaccount.com"
  }

  override_data {
    target = data.google_storage_bucket.existing[0]
    values = { name = "acme-memstore-memory", uniform_bucket_level_access = true, public_access_prevention = "enforced" }
  }
  override_data {
    target = data.google_bigquery_dataset.existing[0]
    values = { dataset_id = "acme_api", location = "us-central1" }
  }
  override_data {
    target = data.google_service_account.engine[0]
    values = { email = "acme-engine@example-project.iam.gserviceaccount.com" }
  }
  override_data {
    target = data.google_service_account.ingest[0]
    values = { email = "acme-ingest@example-project.iam.gserviceaccount.com" }
  }
  override_resource {
    target = google_bigquery_connection.conn
    values = { cloud_resource = { service_account_id = "bqcx-1-abcd@gcp-sa-bigquery-condel.iam.gserviceaccount.com" } }
  }
  override_data {
    target = data.google_cloud_run_v2_service_iam_policy.engine
    values = {
      policy_data = "{\"bindings\":[{\"role\":\"projects/example-project/roles/acme_engine_run_self\",\"members\":[\"serviceAccount:acme-engine@example-project.iam.gserviceaccount.com\"]},{\"role\":\"roles/run.invoker\",\"members\":[\"serviceAccount:bqcx-1-abcd@gcp-sa-bigquery-condel.iam.gserviceaccount.com\"]}]}"
    }
  }
}

run "the_templates_accounts_need_its_bucket_and_dataset_too" {
  command = plan

  variables {
    bucket             = "example-memstore-data"
    existing_engine_sa = "acme-engine@example-project.iam.gserviceaccount.com"
  }

  override_data {
    target = data.google_service_account.engine[0]
    values = { email = "acme-engine@example-project.iam.gserviceaccount.com" }
  }

  expect_failures = [terraform_data.template_whole]
}
