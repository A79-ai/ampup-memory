# BYOVPC on AWS: the customer brings the VPC and subnets and this module creates every role. The vendor builds the
# EKS cluster inside that VPC as a management role with no permission to create or change any network resource but
# its own tagged security groups. See README.md and docs/design/privileges.md.

module "runtime" {
  source = "../modules/runtime"

  name                       = var.name
  region                     = var.region
  cluster_name               = var.name
  bucket                     = var.bucket
  bucket_versioning          = var.bucket_versioning
  kms_key_arn                = var.kms_key_arn
  secret_prefix              = var.secret_prefix
  glue_database_prefix       = var.glue_database_prefix
  bedrock_models             = var.bedrock_models
  bedrock_model_arns         = var.bedrock_model_arns
  image_repository_arns      = var.image_repository_arns
  k8s_namespace              = var.k8s_namespace
  engine_k8s_service_account = var.engine_k8s_service_account
  agent_k8s_service_account  = var.agent_k8s_service_account
  tag_key                    = var.tag_key
  tag_value                  = var.name
  tags                       = var.tags
}

module "vendor" {
  source = "../modules/vendor"

  name                          = var.name
  region                        = var.region
  vendor_principal_arn          = var.vendor_principal_arn
  external_id                   = var.external_id
  vendor_access_enabled         = var.vendor_access_enabled
  cluster_name                  = var.name
  allow_public_cluster_endpoint = var.allow_public_cluster_endpoint
  cluster_kms_key_arn           = var.cluster_kms_key_arn
  cluster_role_arn              = module.runtime.cluster_role_arn
  nodes_role_arn                = module.runtime.nodes_role_arn
  engine_role_arn               = module.runtime.engine_role_arn
  agent_role_arn                = module.runtime.agent_role_arn
  secret_prefix                 = var.secret_prefix
  tag_key                       = var.tag_key
  tag_value                     = var.name
  tags                          = var.tags

  create_network = false
  vpc_id         = var.vpc_id
}
