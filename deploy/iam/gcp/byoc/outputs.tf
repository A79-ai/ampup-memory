output "vendor_service_account" {
  description = "Give this to the vendor: the account it impersonates to install and upgrade memstore."
  value       = module.vendor.service_account
}
output "vendor_access_enabled" {
  value = module.vendor.enabled
}
output "bucket" {
  value = module.runtime.bucket
}
output "dataset" {
  value = module.runtime.dataset
}
output "engine_service_account" {
  value = module.runtime.engine_service_account
}
output "ingest_service_account" {
  value = module.runtime.ingest_service_account
}
output "agent_service_account" {
  description = "The vendor grants this read access on its image and signature repositories (in the vendor's project)."
  value       = module.runtime.agent_service_account
}
output "nodes_service_account" {
  description = "The vendor grants this read access on its image repository, so nodes can pull the engine image."
  value       = module.runtime.nodes_service_account
}
output "revoke" {
  description = "How to cut the vendor's access. Data and runtime identities stay."
  value       = "terraform apply -var vendor_access_enabled=false (with your other -var flags), then: kubectl -n ${var.k8s_namespace} scale deployment/memstore-agent --replicas=0"
}
