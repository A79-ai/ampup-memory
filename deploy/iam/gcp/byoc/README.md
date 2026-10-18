# GCP BYOC

The vendor builds memstore's VPC, GKE cluster (or Cloud Run services) and workloads in your project, as a
service account this module creates. You apply this once, as a project owner; the vendor's account can't change
any of it. Permissions: [docs/privileges.md](../../../../docs/privileges.md#gcp).

```sh
cd deploy/iam/gcp/byoc
terraform init
terraform apply \
  -var project=acme-memstore \
  -var bucket=acme-memstore-memory \
  -var vendor_principal=serviceAccount:deployer@<vendor project>.iam.gserviceaccount.com
terraform output vendor_service_account   # send to the vendor
terraform output agent_service_account    # the vendor lets it read image signatures
terraform output nodes_service_account    # the vendor lets it pull the engine image
```

Once the vendor has created the GKE cluster, bind the engine and agent pods to their accounts (Workload Identity
names the cluster's identity pool, which exists only then):

```sh
terraform apply ... -var gke_workload_identity_ready=true
```

For the Cloud Run engine with the BigQuery surface and scheduled ingest (what `deploy/gcp/terraform` builds), add
`-var cloud_run=true` (and `-var gke=false` if there is no cluster). After the vendor creates the BigQuery
connection, apply again with `-var bigquery_connection_service_account=<its service account>`.

| Variable | Default | |
|---|---|---|
| `project`, `bucket`, `vendor_principal` | required | `vendor_principal` is an IAM member: `serviceAccount:…`, `principal://…` or `principalSet://…` (Workload Identity Federation) |
| `region` | `us-central1` | |
| `name` | `memstore` | Prefix of every resource; grants are narrowed to it |
| `vendor_access_enabled` | `true` | `false` revokes the vendor's access |
| `gke`, `cloud_run` | `true`, `false` | Which runtime to grant for |
| `secret_prefix` | `memstore-` | Secrets the engine reads and the vendor writes |
| `bucket_versioning` | `true` | |
| `k8s_namespace`, `engine_k8s_service_account`, `agent_k8s_service_account` | `memstore`, `memstore`, `memstore-agent` | Must match the manifests |

**Revoke:** `terraform apply ... -var vendor_access_enabled=false`. The bucket, dataset and runtime accounts stay.
See [Revoking access](../../../../docs/privileges.md#revoking-access).

GCP keeps a deleted custom role id reserved for up to 37 days (`memstore_vendor_base`, …); to reinstall sooner, use
another `name`.
