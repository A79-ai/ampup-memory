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
  project          = "example-project"
  bucket           = "example-memstore-data"
  vendor_principal = "serviceAccount:deployer@vendor-project.iam.gserviceaccount.com"
  cloud_run        = true # every role the module can grant, GKE's and Cloud Run's
  network_project  = "example-host-project"
  subnetwork       = "memstore-nodes"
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
    condition     = strcontains(module.vendor.conditions.run, "startsWith(\"memstore-\")") && strcontains(module.vendor.conditions.secrets, "startsWith(\"memstore-\")")
    error_message = "Cloud Run and Secret Manager grants must be narrowed to the install's names"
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
