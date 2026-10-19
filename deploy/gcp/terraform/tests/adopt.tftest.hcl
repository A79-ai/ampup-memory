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
