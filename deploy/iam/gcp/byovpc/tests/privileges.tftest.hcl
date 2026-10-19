# Plans the module offline (no Google credentials; nothing is created) and checks the promises docs/privileges.md
# makes about the vendor's service account. Run: terraform init -backend=false && terraform test   (Terraform >= 1.7)

provider "google" {
  project      = "example-project"
  region       = "us-central1"
  access_token = "offline"
}

override_data {
  target = data.google_project.this
  values = { number = "123456789012" }
}

variables {
  project                             = "example-project"
  bucket                              = "example-memstore-data"
  vendor_principal                    = "serviceAccount:deployer@vendor-project.iam.gserviceaccount.com"
  cloud_run                           = true # every role the module can grant, GKE's and Cloud Run's
  dedicated_project                   = true
  cloud_run_deployed                  = true
  gke_workload_identity_ready         = true
  bigquery_connection_service_account = "bq-connection@example-project.iam.gserviceaccount.com"
  network_project                     = "example-host-project"
  subnetwork                          = "memstore-nodes"
}

run "vendor_is_least_privilege" {
  command = plan

  # No IAM administration, no data reads, no deletion of data stores, no Kubernetes exec or Secret reads.
  assert {
    condition = length([
      for p in flatten(values(module.vendor.custom_roles)) : p
      if endswith(p, ".setIamPolicy") || startswith(p, "iam.roles.") || startswith(p, "serviceusage.services.enable")
      || contains([
        "secretmanager.versions.access", "bigquery.tables.getData", "bigquery.tables.updateData",
        "bigquery.datasets.delete", "bigquery.datasets.update", "storage.buckets.delete", "storage.buckets.update",
        "storage.objects.list", "container.secrets.get", "container.secrets.list", "container.pods.exec",
        "container.pods.attach", "container.pods.portForward", "container.pods.getLogs", "container.clusterRoles.create",
        "container.clusterRoleBindings.create", "iam.serviceAccounts.getAccessToken", "iam.serviceAccountKeys.create",
        "run.jobs.run", "run.jobs.runWithOverrides",
      ], p)
    ]) == 0
    error_message = "the vendor can administer IAM, read data or delete a data store"
  }

  # Object writes only under _bin/ of the memory bucket.
  assert {
    condition = alltrue([
      for k, perms in module.vendor.custom_roles :
      k == "bin" || length([for p in perms : p if startswith(p, "storage.objects.")]) == 0
    ])
    error_message = "storage.objects.* may only be in the _bin/ role"
  }
  assert {
    condition     = module.vendor.conditions.bin == "resource.name.startsWith(\"projects/_/buckets/example-memstore-data/objects/_bin/\")"
    error_message = "the _bin/ role must be conditioned on that prefix"
  }

  # Named resources only.
  assert {
    condition     = strcontains(module.vendor.conditions.secrets, "startsWith(\"projects/123456789012/secrets/memstore-\")")
    error_message = "Secret Manager grants must be narrowed to the install's secrets"
  }
  assert {
    condition = !contains(keys(module.vendor.custom_roles), "network") && length([
      for p in flatten(values(module.vendor.custom_roles)) : p if startswith(p, "compute.") && !endswith(p, "Operations.get")
    ]) == 0
    error_message = "BYOVPC: the vendor holds no permission on network resources beyond the customer's subnet"
  }
  assert {
    condition     = module.vendor.byovpc_subnet_grants == 1
    error_message = "BYOVPC: the vendor uses the customer's one subnet"
  }

  assert {
    condition     = module.vendor.impersonation_grants == 1 && module.vendor.disabled == false
    error_message = "vendor access is on by default"
  }
}

run "revoke_keeps_data_and_runtime" {
  command = plan

  variables {
    vendor_access_enabled = false
  }

  assert {
    condition     = module.vendor.impersonation_grants == 0 && module.vendor.disabled == true
    error_message = "with vendor access off, the impersonation grant is gone and the account is disabled"
  }
  assert {
    condition     = module.runtime.bucket == "example-memstore-data" && module.runtime.dataset == "memstore_api"
    error_message = "revoking vendor access must keep the bucket and dataset"
  }
}

# Every condition fails closed: it grants only on a resource of a named type whose name matches, never on
# "anything that isn't type X" (the shape that let roles/run.invoker apply project-wide).
run "conditions_fail_closed" {
  command = plan

  assert {
    condition = alltrue([
      for c in concat(values(module.vendor.conditions), values(module.runtime.project_conditions)) :
      !strcontains(c, "!=") && !strcontains(c, "!(")
    ])
    error_message = "a condition has a negated (fail-open) clause"
  }
  assert {
    condition = alltrue([
      for k, c in module.vendor.conditions :
      k == "bin" || startswith(c, "resource.type ==") || startswith(c, "(resource.type ==")
    ])
    error_message = "a vendor condition must check the resource type before the name"
  }
}

# Cloud Run has no IAM resource attributes, so its grants are made on the engine service and the two jobs, never
# on the project; and only once they exist.
run "cloud_run_grants_per_resource" {
  command = plan

  assert {
    condition = (
      module.runtime.cloud_run_grants.connection_invokes_engine.resource == "service/memstore-engine" &&
      module.runtime.cloud_run_grants.connection_invokes_engine.role == "roles/run.invoker" &&
      module.runtime.cloud_run_grants.connection_invokes_engine.member == "serviceAccount:bq-connection@example-project.iam.gserviceaccount.com" &&
      module.runtime.cloud_run_grants.engine_run_self.resource == "service/memstore-engine" &&
      module.runtime.cloud_run_grants.ingest_runs_load.resource == "job/memstore-load" &&
      module.runtime.cloud_run_grants.scheduler_runs_ingest.resource == "job/memstore-ingest"
    )
    error_message = "Cloud Run grants must be on the engine service and the load and ingest jobs"
  }
  assert {
    condition = alltrue([
      for p in flatten(values(module.runtime.project_grants)) :
      !startswith(p, "roles/run.") && (!startswith(p, "run.") || p == "run.operations.get")
    ])
    error_message = "no runtime identity may hold a Cloud Run role or permission on the project (only operation status)"
  }
  assert {
    condition     = !contains(keys(module.vendor.conditions), "run")
    error_message = "no Cloud Run grant may pretend to be narrowed by a condition"
  }
}

run "cloud_run_grants_wait_for_the_resources" {
  command = plan

  variables {
    cloud_run_deployed = false
  }

  assert {
    condition     = length(module.runtime.cloud_run_grants) == 0
    error_message = "no Cloud Run grant before the services and jobs exist"
  }
}

# Workload Identity trusts memstore/memstore in every cluster of the project: the project must be memstore's alone,
# and the vendor may only create the cluster named for the install.
run "shared_project_refused" {
  command = plan

  variables {
    dedicated_project = false
  }

  expect_failures = [terraform_data.dedicated_project]
}

run "vendor_creates_only_its_cluster" {
  command = plan

  assert {
    condition     = module.vendor.conditions.cluster == "resource.type == \"container.googleapis.com/Cluster\" && resource.name.extract(\"/clusters/{c}\") == \"memstore\""
    error_message = "cluster lifecycle permissions must be limited to the cluster named for the install"
  }
  assert {
    condition = alltrue([
      for k, perms in module.vendor.custom_roles : k == "cluster" || length(setintersection(toset(perms), toset([
        "container.clusters.create", "container.clusters.update", "container.clusters.delete",
        "container.clusters.getCredentials",
      ]))) == 0
    ])
    error_message = "cluster create, update, delete and credentials may only be in the conditioned cluster role"
  }
  assert {
    condition = toset(module.runtime.workload_identity_members) == toset([
      "serviceAccount:example-project.svc.id.goog[memstore/memstore]",
      "serviceAccount:example-project.svc.id.goog[memstore/memstore-agent]",
    ])
    error_message = "Workload Identity binds exactly the engine's and the agent's Kubernetes service accounts"
  }
}

run "outputs_hand_the_data_stores_to_init_and_deploy" {
  command = plan

  assert {
    condition     = output.init_flags == "--existing-bucket example-memstore-data --existing-dataset memstore_api --iam-template memstore"
    error_message = "init_flags must adopt this module's bucket and dataset, and say the template is applied"
  }
  assert {
    condition = output.terraform_vars == join(" ", [
      "-var project=example-project -var region=us-central1 -var name=memstore",
      "-var existing_bucket=example-memstore-data -var existing_dataset=memstore_api",
      "-var existing_engine_sa=memstore-engine@example-project.iam.gserviceaccount.com",
      "-var existing_ingest_sa=memstore-ingest@example-project.iam.gserviceaccount.com",
    ])
    error_message = "terraform_vars must adopt this module's bucket, dataset and accounts"
  }
  assert {
    condition     = startswith(output.after_vendor_deploys, "-var cloud_run_deployed=true -var bigquery_connection_service_account=")
    error_message = "after_vendor_deploys must say how to make the grants on what the vendor deployed"
  }
}

run "without_cloud_run_there_is_no_dataset_to_hand_over" {
  command = plan

  variables {
    cloud_run = false
  }

  assert {
    condition     = output.init_flags == "--existing-bucket example-memstore-data" && output.dataset == null
    error_message = "without Cloud Run, only the bucket is handed over"
  }
  assert {
    condition     = output.terraform_vars == "-var existing_bucket=example-memstore-data"
    error_message = "without Cloud Run, only the bucket is handed over"
  }
}

# The project's APIs are enabled here, so init and deploy/gcp/terraform only check them: the vendor may list them
# and read the IAM policies that show this module's grants, and change neither.
run "the_vendor_checks_what_the_template_made_and_changes_none_of_it" {
  command = plan

  assert {
    condition = alltrue([
      for p in flatten(values(module.vendor.custom_roles)) :
      !startswith(p, "serviceusage.") || p == "serviceusage.services.list"
    ])
    error_message = "the vendor may list enabled APIs, never enable or disable one"
  }
  assert {
    condition = length([
      for p in flatten(values(module.vendor.custom_roles)) : p
      if startswith(p, "iam.serviceAccounts.create") || startswith(p, "iam.serviceAccounts.delete")
      || startswith(p, "resourcemanager.projects.set")
    ]) == 0
    error_message = "the vendor may create no service account and change no project IAM"
  }
  assert {
    condition = alltrue([
      for a in ["run", "bigquery", "bigqueryconnection", "biglake", "aiplatform", "iam", "storage", "cloudidentity",
      "cloudresourcemanager", "cloudscheduler"] : contains(keys(google_project_service.apis), a)
    ])
    error_message = "every API init and deploy/gcp/terraform check for is enabled here"
  }
}

run "without_scheduled_ingest_nothing_is_made_for_it" {
  command = plan

  variables {
    scheduled_ingest = false
  }

  assert {
    condition     = module.runtime.ingest_service_account == null && !contains(keys(module.runtime.cloud_run_grants), "scheduler_runs_ingest") && !contains(keys(module.runtime.cloud_run_grants), "ingest_runs_load")
    error_message = "without scheduled ingest, no ingest account and no grant on the ingest or load job"
  }
  assert {
    condition     = contains(keys(module.runtime.cloud_run_grants), "engine_run_self") && contains(keys(module.runtime.cloud_run_grants), "connection_invokes_engine")
    error_message = "the engine service's grants are still made"
  }
  assert {
    condition     = length([for p in flatten(values(module.vendor.custom_roles)) : p if startswith(p, "cloudscheduler.")]) == 0 && !contains(keys(module.vendor.custom_roles), "bin")
    error_message = "without scheduled ingest the vendor holds no Cloud Scheduler or _bin/ rights"
  }
  assert {
    condition     = !contains(keys(google_project_service.apis), "cloudscheduler")
    error_message = "Cloud Scheduler's API is only for scheduled ingest"
  }
  assert {
    condition     = output.init_flags == "--existing-bucket example-memstore-data --existing-dataset memstore_api --iam-template memstore" && !strcontains(output.terraform_vars, "existing_ingest_sa")
    error_message = "init needs no ingest account; deploy/gcp/terraform gets none to adopt"
  }
}
