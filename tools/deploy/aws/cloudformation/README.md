# AmpUp Memory on AWS: one CloudFormation stack

[`memstore.yaml`](memstore.yaml) installs AmpUp Memory in your own AWS account. One stack makes the cluster, the
memory's bucket, the HTTPS URL, and the org with its first admin. It takes about 20 minutes. You then sign Claude Code
in with `/ampup-memory:login <Url>`. Everything runs in your account: the memory stays in your bucket and Glue
databases, and model calls go where you choose (`ModelProvider`, no default): Amazon Bedrock in your account,
OpenRouter with your key, or your own LiteLLM or other OpenAI-compatible gateway. The vendor gets no role in the account. Updates
come from the deployment agent in the cluster, which pulls signed desired state from the control plane. Support is
the control plane's break-glass support sessions, which a person in your org approves.

us-east-1 is the first region. The stack works in any region with EKS Auto Mode, CloudFront (and, with Bedrock, the
profile you pick), as long as the bootstrap code is published to a bucket in that region.

## What it creates

| Resource | Why |
|---|---|
| A VPC, 2 public and 2 private subnets, an internet gateway | The nodes run in the public subnets. There's no NAT gateway, to keep the cost down: nodes reach out through their own public addresses, and their security group admits nothing from the internet. The ALB is internal, in the private subnets, which have no route out. |
| An EKS Auto Mode cluster, with its cluster and node roles | AWS runs the nodes, the load balancer controller and the EBS driver. Authentication is `API` (access entries only), and nobody is an admin just because they created the stack. Whoever launched it can read the `memstore` namespace (below). |
| An S3 bucket: public access blocked, TLS only, versioned, encrypted | The memory (Iceberg tables, episode bodies, the search index). **Kept when the stack is deleted.** |
| Glue databases `ms<id>_memory_*` (made by the engine) | The Iceberg catalog. `<id>` is the first 8 hex digits of the stack's id, so installs in one account and region (one per org, or a reinstall after a delete) each keep their own. Installs made before the prefix keep their unprefixed `memory_*` databases through updates. |
| Engine and agent roles, with EKS Pod Identity associations | The engine role can use the bucket, the install's `ms<id>_memory_*` Glue databases (and unprefixed `memory_*`, an older install's), and the one Bedrock inference profile. The agent role can read the engine's ECR repository. Each role's trust is pinned to this cluster, the `memstore` namespace and its own service account. |
| A Secrets Manager secret | The engine's operator admin key (`msk_…`). |
| A Lambda function, with an EKS access entry, and three custom resources | Applies memstore in the cluster (below), and removes it when the stack is deleted. |
| A CloudFront distribution with a VPC origin | HTTPS on its `*.cloudfront.net` certificate, with no caching. The VPC origin reaches the internal ALB inside the VPC, and the ALB's security group admits only CloudFront's VPC origin service group, so nothing but this CloudFront reaches it and the hop behind CloudFront never crosses the internet. The VPC origin is named `ampup-memory-<id>-engine` (the stack id's first 8 hex digits): CloudFront names are one per account, so an org's stack in a second region would clash on its stack name. |

What the function applies, in the `memstore` namespace:

- the engine Deployment, its image pinned by digest;
- its Service, and an Ingress that makes the ALB;
- the deployment agent and its admission policy, the same as [`../../agent/k8s/agent.yaml`](../../agent/k8s/agent.yaml);
- a Job that enrolls the install with the control plane and keeps the credential as the Secret `memstore-deployment`.

When the engine answers, the function calls the engine's `/admin` over the URL to:

- create the org;
- make `AdminEmail` its admin;
- bind the org to its Auth0 Organization.

## Parameters

The control plane's quick-create link passes these five:

| Parameter | |
|---|---|
| `EnrollmentToken` | One-time token from the control plane (`POST /orgs/<org>/deployments`). Empty means the install isn't enrolled, which also means no updates. |
| `ControlPlaneUrl` | The control plane, over https. |
| `Org` | The memstore org id. |
| `Auth0Org` | The org's Auth0 Organization (`org_…`). |
| `AdminEmail` | The org's first admin. |

These have no default in this repository. A published copy of the template sets them (see "Publishing"):

| Parameter | |
|---|---|
| `EngineImage` | `<repository>[:<tag>]@sha256:<digest>`. The agent upgrades only from this repository. |
| `Auth0Issuer`, `Auth0ClientIds`, `Auth0CliClientId`, `Auth0CliCallbackPort` | The Auth0 tenant people sign in through: its issuer, the client ids it accepts, the CLI's client, and that client's loopback port. With no issuer, the engine has no sign-in and only the admin key works. |
| `BootstrapCodeBucket`, `BootstrapCodeKey` | Where the function's zip is. |
| `ModelProvider` | `bedrock`, `openrouter` or `gateway`, with no default. Bedrock grants the engine's role one inference profile (`BedrockModel`); with the others the role can invoke no Bedrock model. |
| `ModelGatewayEndpointService` | For a gateway that isn't on the internet: the AWS PrivateLink endpoint service it is published as (`com.amazonaws.vpce.<region>.vpce-svc-…`), in the stack's region. The stack makes an interface endpoint to it in its own VPC, reachable from that VPC only, and the engine's pod maps the URL's host name to the endpoint's addresses, so TLS still checks the gateway's own certificate. The service must accept this account (allowlist it as a principal, and accept the connection if acceptance is required). Without it, the gateway must be reachable over the internet. The stack's subnets go in two zones the service is in, so its load balancer needs at least two (three is safer); a service that covers fewer, or doesn't allow the account, fails the launch within minutes. Chosen at launch only: adding it to a stack made without it would move the stack's subnets, which an update can't do. |
| `ModelGatewayCaCert` | For a gateway whose certificate your own (internal) CA signed: that CA's certificate, PEM. The engine trusts it beside the public CAs. CloudFormation's form may join the PEM's lines; the stack reads it back either way. Not needed for a public certificate or an `http://` URL. |
| `ModelGatewayUrl`, `Model`, `ModelApiKey` | For a gateway: its OpenAI-compatible base URL and the model every role uses. For OpenRouter: the key, and optionally a model (else the engine's defaults per role). The key goes to a Secrets Manager secret in your account that only the bootstrap function reads; it is never sent to AmpUp. A new key given in a stack update reaches the engine: the update rolls it onto the new key. |

Defaults you can change: `BedrockModel` (`us.anthropic.claude-haiku-4-5-20251001-v1:0`, which must be a
cross-region inference profile) and `KubectlImage` (the enrollment Job's).

## Before you create it

- With Bedrock: Anthropic models need a one-time use-case form per account (Bedrock console, Model access). Without
  it, extraction fails with `AccessDenied` from Bedrock.
- With OpenRouter or a gateway: its key (and the gateway's URL and model name), typed into the stack's form.
- A gateway the stack can't reach over the internet: publish it as a PrivateLink endpoint service (a Network Load
  Balancer in front of it) that allows this account, and give the service's name. A gateway outside AWS needs the
  stack in your own network instead (bring your own VPC, not yet offered).
- The stack needs `CAPABILITY_IAM` (it makes unnamed roles).
- The region needs room for one more VPC (5 per region by default).

## Who can launch it

Whoever creates the stack needs the permissions in [`launch-policy.json`](launch-policy.json), published beside the
template (`.../launch-policy.json`). Administrator access is not needed. The policy:

- **Launches only this template:** `cloudformation:CreateStack` and `UpdateStack` only for stacks named
  `ampup-memory-*`, and only from A79's template buckets, each named exactly (`cloudformation:TemplateUrl`). A
  wildcard in the bucket's name would admit a look-alike bucket anyone can create. Publishing to a new region means
  adding its bucket's URL here.
- **Creates resources only through CloudFormation:** every EC2, EKS, IAM, S3, Lambda, Secrets Manager and CloudFront
  action carries `aws:CalledVia: cloudformation.amazonaws.com`, so it can't be used from the console or the CLI
  directly.
- **Scopes IAM to the stack's own roles:** roles named `ampup-memory-*` only (CloudFormation names them
  `<stack>-<resource>-<suffix>`), attaching only the eight AWS managed policies the template names, and passing them
  only to EKS, EKS Pod Identity, EC2 and Lambda. Service-linked roles only for EKS, Elastic Load Balancing and
  CloudFront VPC origins, which AWS makes once per account.
- **Names its resources by the stack** where AWS lets a policy say so: the cluster, the bucket, the function and the
  roles are `ampup-memory-*`. The VPC's parts, the secret and the CloudFront distribution have ids AWS picks, so
  those statements are bound by `aws:CalledVia` and the template instead.

What it still allows, by design:

- The template's parameters are the launcher's to set, as on any quick-create link: `EngineImage`, `KubectlImage`
  and `BootstrapCodeBucket`/`Key` choose the code the stack runs. That code runs only as the stack's own roles
  below, whose policies the pinned template fixes, so it reaches nothing those roles don't.
- A few reads on any resource, for the console and kubectl: the quick-create page lists SNS topics and IAM roles
  (`sns:ListTopics`, `iam:ListRoles`, which show names and trust policies, not permissions), and `aws eks
  update-kubeconfig` reads the cluster's endpoint (`eks:DescribeCluster`).
- Anyone holding the policy can update or delete any `ampup-memory-*` stack in the account, so a colleague can
  manage an install someone else launched. Deleting the stack keeps the memory's bucket.
- The resource statements are bound to `aws:CalledVia: cloudformation.amazonaws.com`, not to this stack. A
  principal that can also create other stacks (from another policy) could use them to make `ampup-memory-*` roles of
  its own: give this policy to people who can't.

The stack's own roles (what memstore runs as) are separate and narrower still: see the `EngineRole`, `AgentRole` and
`BootstrapRole` policies in the template and [docs/design/privileges.md](../../../../docs/design/privileges.md).

Check a change with `python3 tools/deploy/aws/cloudformation/check-launch-policy.py` (CI runs it): it fails when the
template creates a resource type, or attaches a managed policy, the launch policy doesn't cover.

## Publishing

```bash
tools/deploy/aws/cloudformation/publish.sh <bucket> memstore/latest/ \
  EngineImage=<account>.dkr.ecr.<region>.amazonaws.com/<repo>:<tag>@sha256:<digest> \
  Auth0Issuer=https://<tenant>/ Auth0ClientIds=<ids> Auth0CliClientId=<id> Auth0CliCallbackPort=<port>
```

This uploads the function's zip (its key carries a hash, so a stack update picks up new code), then the template
with those defaults and the zip's location filled in. It prints the template URL. The bucket must be in the stacks'
region, and both objects must be readable by whoever opens the quick-create link. The quick-create link:

```
https://console.aws.amazon.com/cloudformation/home?region=us-east-1#/stacks/quickcreate
  ?templateURL=<template URL>&stackName=ampup-memory
  &param_ControlPlaneUrl=…&param_Org=…&param_Auth0Org=…&param_AdminEmail=…&param_EnrollmentToken=…
```

## After it's created

- The `LoginCommand` output is the line to run in Claude Code.
- To administer the engine, read the admin key and sign in with it:
  `aws secretsmanager get-secret-value --secret-id <AdminKeySecret output>`, then
  `ampup-memory auth login --server <Url> --api-key …`.
- kubectl: whoever launched the stack can read the `memstore` namespace (`AmazonEKSViewPolicy`): the function
  finds them in CloudTrail's CreateStack event and gives their role or user an access entry. The `KubectlAccess`
  output says who, or why not. Then `aws eks update-kubeconfig --name <stack
  name>` and `kubectl -n memstore get pods`, `kubectl -n memstore logs deploy/memstore`. To change things, give a
  role `AmazonEKSClusterAdminPolicy` (`aws eks create-access-entry` and `associate-access-policy`).
- If the engine doesn't come up, `KubeEngine`'s failure reason says why: the pod's state, the engine's last error
  and the namespace's warnings. It fails as soon as the engine has crashed 3 times, instead of waiting out 15
  minutes. The function's log has the whole picture.
- Without kubectl, the function reports what runs. It only reads, and returns no secret:
  `aws lambda invoke --function-name <function> --payload '{"Diagnose":{"ClusterName":"<stack>","Region":"<region>"}}' out.json`.
  It returns the pods, their last log lines, the namespace's events, the nodes, and the Ingress, engine, agent and
  enrollment status.

## Updates and deletion

- A stack update applies the template's objects again. It keeps the engine's running image: after install, the
  image belongs to the agent and follows the control plane's desired state. A new `EnrollmentToken` enrolls an
  install that has no credential yet.
- Deleting the stack first tells the control plane the install is going away (a Job runs `ampup-memory deployment
  retire` with the stack's deployment credential), so the deployment is revoked instead of turning stale in the
  console. It is best-effort and waits at most 3 minutes: an engine image without `retire`, or a control plane that
  can't be reached, only leaves the deployment for an admin to revoke on the console's Deployments page.
- It then removes the Ingress and waits for the ALB to go. Then it removes the namespace, the
  cluster and the network. The bucket and the Glue databases stay. To remove the memory too, delete them yourself.
  Installing again in the same account and region makes new Glue databases under the new stack's id, so the old
  ones don't get in its way. They still name the old bucket's tables: delete them with the bucket
  (`aws glue delete-database --name <name>`).
- A CLI or tool that reads the store directly (`AMPUP_MEMORY_PLATFORM=aws`) needs the engine's
  `AMPUP_MEMORY_GLUE_DATABASE_PREFIX` too: `ms<id>_`, as the Glue database names show.

## Not done yet

- Image signatures: the agent runs with `AMPUP_MEMORY_AGENT_ALLOW_UNSIGNED=1` until AWS images are signed. The
  admission policy still pins the repository and requires a digest.
- The hop from CloudFront's VPC origin to the ALB is HTTP inside the VPC. HTTPS there would need a certificate
  for a name of the buyer's own.
- CloudFront's origin read timeout is 60 s. An MCP response that streams silently for longer is cut off.
- One region at a time: the function's code is read from a bucket in the stack's own region.
