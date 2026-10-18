# IAM templates: BYOC and BYOVPC

Terraform the **customer** applies in their own GCP project or AWS account before memstore is installed there. It
creates the identity the vendor manages the install as, the identities memstore runs as, and the bucket (and on
GCP the BigQuery dataset) that holds the memory. Every permission, its scope, its reason and what breaks without
it are in [docs/privileges.md](../../docs/privileges.md).

| | Vendor creates | Customer brings | GCP | AWS |
|---|---|---|---|---|
| BYOC | VPC, cluster, workloads | the project or account | [`gcp/byoc`](gcp/byoc) | [`aws/byoc`](aws/byoc) |
| BYOVPC | cluster, workloads | VPC and subnets | [`gcp/byovpc`](gcp/byovpc) | [`aws/byovpc`](aws/byovpc) |

`gcp/modules` and `aws/modules` hold the shared parts: `runtime` (workload identities and data stores) and
`vendor` (the management identity; its network permissions differ by variant).

## Revoking the vendor's access

```sh
terraform apply -var vendor_access_enabled=false   # plus the -var flags you installed with
```

GCP: removes the vendor's impersonation grant and disables the management service account. AWS: deletes the
management role and its policies. Data, runtime identities and the running engine stay. To also stop upgrades,
scale the agent to zero (`kubectl -n memstore scale deployment/memstore-agent --replicas=0`); on AWS, delete the
vendor's EKS access entry. Details: [docs/privileges.md](../../docs/privileges.md#revoking-access).

## Checking a change

```sh
terraform fmt -check -recursive deploy/iam
for m in deploy/iam/*/modules/*/ deploy/iam/*/byoc deploy/iam/*/byovpc; do
  terraform -chdir=$m init -backend=false && terraform -chdir=$m validate
  [ ! -d $m/tests ] || terraform -chdir=$m test      # offline plan tests, Terraform >= 1.11
done
deploy/iam/check_permissions.py --gcp-project <a project you can read>   # every action and permission exists
```

CI (`.github/workflows/ci.yml`, job `iam-templates`) runs all of it except the GCP half of the permission check,
which needs a gcloud login. None of it touches a cloud account. When you add a permission, add its row to
docs/privileges.md.
