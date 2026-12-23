# AmpUp Memory on AWS: one CloudFormation stack

[`memstore.yaml`](memstore.yaml) installs AmpUp Memory in your own AWS account. One stack makes the cluster, the
memory's bucket, the HTTPS URL, and the org with its first admin. It takes about 25 minutes. You then sign Claude Code
in with `/ampup-memory:login <Url> --org <Org>` (the stack's `LoginCommand` output). Everything runs in your account: the memory stays in your bucket and Glue
databases, and model calls go where you choose (`ModelProvider`, no default): Amazon Bedrock in your account,
OpenRouter with your key, or your own LiteLLM or other OpenAI-compatible gateway. The vendor gets no role in the account. Updates
come from the deployment agent in the cluster, which pulls signed desired state from the control plane. Support is
the control plane's break-glass support sessions, which a person in your org approves.

us-east-1 is the first region. The stack works in any region with EKS Auto Mode, CloudFront (and, with Bedrock, the
profile you pick), as long as the bootstrap code is published to a bucket in that region.

## What it creates

| Resource | Why |
|---|---|
| A VPC, 2 public and 2 private subnets, an internet gateway (none of these in [your own VPC](#your-own-vpc)) | The nodes run in the public subnets. There's no NAT gateway, to keep the cost down: nodes reach out through their own public addresses, and their security group admits nothing from the internet. The ALB is internal, in the private subnets, which have no route out. |
| An EKS Auto Mode cluster, with its cluster and node roles | AWS runs the nodes, the load balancer controller and the EBS driver. Authentication is `API` (access entries only), and nobody is an admin just because they created the stack. Whoever launched it can read the `memstore` namespace (below). |
| An S3 bucket: public access blocked, TLS only, versioned, encrypted | The memory (Iceberg tables, episode bodies, the search index). **Kept when the stack is deleted.** |
| Glue databases `ms<id>_memory_*` (made by the engine) | The Iceberg catalog. `<id>` is the first 8 hex digits of the stack's id, so installs in one account and region (one per org, or a reinstall after a delete) each keep their own. Installs made before the prefix keep their unprefixed `memory_*` databases through updates. |
| Engine and agent roles, with EKS Pod Identity associations | The engine role can use the bucket, the install's `ms<id>_memory_*` Glue databases (and unprefixed `memory_*`, an older install's), and the one Bedrock inference profile. The agent role can read the engine's ECR repository. Each role's trust is pinned to this cluster, the `memstore` namespace and its own service account. |
| A Secrets Manager secret | The engine's operator admin key (`msk_…`). |
| A Lambda function, with an EKS access entry, and its custom resources | Applies memstore in the cluster (below), and removes it when the stack is deleted. |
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
| `ModelGatewayEndpointService` | For a gateway that isn't on the internet: the AWS PrivateLink endpoint service it is published as (`com.amazonaws.vpce.<region>.vpce-svc-…`), in the stack's region. The stack makes an interface endpoint to it in its own VPC, reachable from that VPC only, and the engine's pod maps the URL's host name to the endpoint's addresses, so TLS still checks the gateway's own certificate. The service must accept this account (allowlist it as a principal, and accept the connection if acceptance is required). Without it, the gateway must be reachable over the internet. The endpoint gets two small subnets of its own in zones the service is in, so its load balancer needs at least two (three is safer); a service that covers fewer, or doesn't allow the account, fails within minutes. It can be set, changed or cleared in a stack update: the cluster's own subnets never move. |
| `ModelGatewayCaCert` | For a gateway whose certificate your own (internal) CA signed: that CA's certificate, PEM. The engine trusts it beside the public CAs. CloudFormation's form may join the PEM's lines; the stack reads it back either way. Not needed for a public certificate or an `http://` URL. |
| `ModelGatewayUrl`, `Model`, `ModelApiKey` | For a gateway: its OpenAI-compatible base URL and the model every role uses. For OpenRouter: the key, and optionally a model (else the engine's defaults per role). The key goes to a Secrets Manager secret in your account that only the bootstrap function reads; it is never sent to AmpUp. A new key given in a stack update reaches the engine: the update rolls it onto the new key. |

For [your own VPC](#your-own-vpc), all empty otherwise:

| Parameter | |
|---|---|
| `VpcId` | The VPC to install into. Empty: the stack makes its own. Fixed once the stack exists. |
| `SubnetIds` | Two or three private subnets in different zones, comma-separated with no spaces, for the cluster and its nodes. |
| `AlbSubnetIds` | Optional: private subnets in two or more zones for the internal ALB. Empty: `SubnetIds`. |
| `EndpointSubnetIds` | Optional, with `ModelGatewayEndpointService`: subnets for the gateway's PrivateLink endpoint. Empty: those of `SubnetIds` in zones the endpoint service covers. |
| `AllowedCidrs` | Optional: the only networks that may reach the stack's address, as IPv4 ranges separated by commas (`203.0.113.0/24,198.51.100.7/32`). Empty: anyone on the internet, who still has to sign in. See [Who can reach it](#who-can-reach-it). |

Defaults you can change: `BedrockModel` (`us.anthropic.claude-haiku-4-5-20251001-v1:0`, which must be a
cross-region inference profile) and `KubectlImage` (the enrollment Job's).

## Before you create it

- With Bedrock: Anthropic models need a one-time use-case form per account (Bedrock console, Model access). Without
  it, the stack fails within minutes (below), saying so.
- With OpenRouter or a gateway: its key (and the gateway's URL and model name), typed into the stack's form.
- A gateway the stack can't reach over the internet: publish it as a PrivateLink endpoint service (a Network Load
  Balancer in front of it) that allows this account, and give the service's name. A gateway outside AWS (on your
  own network, over Direct Connect or VPN) is reached by installing into [your own VPC](#your-own-vpc) that routes to it.
- The stack needs `CAPABILITY_IAM` (it makes unnamed roles).
- The region needs room for one more VPC (5 per region by default), unless you install into your own.

### What the stack checks first: the model provider

Before it makes the cluster, the stack calls the model provider you chose once, as the engine would (`ModelCheck`).
A model the account can't use, or a key the provider refuses, fails the stack within a few minutes with the reason in
its Events, instead of showing up as an engine alert after an install of about 25 minutes. The bucket isn't made until it
passes, so a failed launch leaves nothing behind.

| `ModelProvider` | What it calls | It fails when |
|---|---|---|
| `bedrock` | Bedrock's Converse with `BedrockModel`, one token, as the stack's bootstrap role (which may invoke that profile only) | Model access for the model isn't enabled in the region (or its use-case form isn't submitted), an SCP or permissions boundary refuses `bedrock:InvokeModel`, or the region doesn't offer the profile |
| `openrouter` | `GET https://openrouter.ai/api/v1/key` with `ModelApiKey`, which costs nothing, then whether `Model` (if given) is one OpenRouter has | OpenRouter refuses the key, the key's credit limit is used up, or it has no such model |
| `gateway` | `POST <ModelGatewayUrl>/chat/completions` with `Model`, `max_tokens` 1, `ModelApiKey` as a bearer token and `ModelGatewayCaCert` trusted, as the engine calls it | The gateway refuses the key (401/403), has no such model or isn't OpenAI-compatible at that URL (404, or a 400 naming the model), its certificate isn't trusted, it answers with a redirect (never followed, so the key goes nowhere else), or it doesn't answer at all |

Each call waits at most 20 seconds. A provider that is only busy or down for a moment (throttling, a 5xx) passes:
only a refusal fails the stack. Not checked:

- A gateway over PrivateLink (`ModelGatewayEndpointService`): only the stack's VPC reaches it, and the check runs
  before the endpoint exists. A key or model the gateway refuses shows up as an engine alert.
- A gateway in [your own VPC](#your-own-vpc): the check runs outside any VPC, where the gateway's name may mean
  another server, so the key is never sent from there. Preflight's reach test tries the gateway from your subnets.
- An update of a running install: its engine's alerts already say what its provider refuses.

### Your own VPC

Give `VpcId` and `SubnetIds`, and the stack makes no VPC, subnet, route table, route or gateway: the cluster, its
nodes and the internal ALB go in your subnets, and go out through your own NAT gateway, transit gateway or firewall.
It still makes, in your VPC, its own security groups (the ALB's, the gateway endpoint's, the reach test's) and, with
`ModelGatewayEndpointService`, the endpoint. It changes none of yours. Launch it with
[`launch-policy-own-vpc.json`](launch-policy-own-vpc.json), which can't make or change network.

`memstore-own-vpc.yaml`, published beside `memstore.yaml`, is the same template for your own VPC only: its form lists
the account's VPCs and subnets to pick from instead of ids to type, and checks the subnets are the VPC's. A stack
launched from either is updated from either (the cluster's subnets reach the stack the same way).

Before it makes anything, the stack checks your network and fails within minutes, listing every problem at once
(`Preflight`):

- The VPC has DNS resolution and DNS hostnames on (`aws ec2 describe-vpc-attribute --attribute enableDnsHostnames`).
- An internet gateway is attached to the VPC. CloudFront's VPC origin requires one, though nothing is routed
  through it; your subnets keep their own routes.
- `SubnetIds` are two or three subnets in different zones, none of them one EKS refuses (by zone id: `use1-az3`, `usw1-az2`,
  `cac1-az3`), each with 140 or more free addresses: about 30 pod addresses a node, times 2 nodes, times 2 while a
  node is replaced, plus 16 for EKS itself. A /24 is ample. `AlbSubnetIds` need 8 free each, in two or more zones,
  none of them one CloudFront's VPC origins can't use (`use1-az3`, `usw1-az2`, `cac1-az3`, `apne1-az3`).
- Each of `SubnetIds` is private, with a default route (`0.0.0.0/0`) out through your own path: a NAT gateway,
  transit gateway, VPN or Direct Connect gateway, firewall endpoint or appliance. A route to the internet gateway is
  refused: the nodes get no public address.
- Their network ACLs let HTTPS (TCP 443) out and answers (TCP 1024-65535) back in; `AlbSubnetIds`' let the load
  balancer answer CloudFront (TCP 1024-65535 out).
- With `ModelGatewayEndpointService`: its service is in two or more of the endpoint subnets' zones.
- From inside each of `SubnetIds` in turn (a small function attached to it only while it runs), each host below
  completes a TLS handshake naming it, so a firewall that filters by name is caught too.

Once the cluster exists, a stack update checks only what can still change: the subnets' free addresses (its own
nodes use them) and the reach test aren't checked again, and its VPC and `SubnetIds` can't change.

```bash
aws ec2 describe-subnets --subnet-ids <ids> \
  --query 'Subnets[].[SubnetId,AvailabilityZoneId,AvailableIpAddressCount]' --output table
```

What the install reaches out to, for a firewall's allow list (all TCP 443; `<region>` is the stack's, and
`<image region>` the one in `EngineImage`'s registry name, which isn't always the stack's):

| Host | Why |
|---|---|
| `api.ecr.<region>.amazonaws.com`, `prod-<region>-starport-layer-bucket.s3.<region>.amazonaws.com` | ECR in the stack's region |
| `<account>.dkr.ecr.<image region>.amazonaws.com`, `api.ecr.<image region>.amazonaws.com`, `prod-<image region>-starport-layer-bucket.s3.<image region>.amazonaws.com` | The engine's image (`EngineImage`): its registry, the pull token and the layers, in the image's region |
| `registry.k8s.io`, and the two hosts it redirects to: a Google Artifact Registry one (`<its region>-docker.pkg.dev`; `us-east5-docker.pkg.dev` from us-east-2) and an S3 one (`prod-registry-k8s-io-<region>.s3.dualstack.<region>.amazonaws.com`) | The enrollment Job's kubectl image (`KubectlImage`). Which two depends on where the request comes from, and Preflight tests only `registry.k8s.io` itself: a firewall's log names them. To skip all three, copy the image to a registry you allow and give it as `KubectlImage` |
| `s3.<region>.amazonaws.com` and `*.s3.<region>.amazonaws.com` (the bucket is reached by its own name), `glue.<region>.amazonaws.com`, `sts.<region>.amazonaws.com`, `eks.<region>.amazonaws.com`, `eks-auth.<region>.api.aws` | The memory's bucket and its catalog (AWS Glue), the nodes' and pods' credentials, the cluster |
| `ControlPlaneUrl`'s host | Enrollment, updates, usage counts |
| `Auth0Issuer`'s host | Sign-in keys |
| `bedrock-runtime.<region>.amazonaws.com`, `openrouter.ai` or your gateway | The models, by `ModelProvider` |

VPC endpoints serve the AWS hosts as well as a NAT does. An S3 gateway endpoint is free and keeps the memory's and
the images' S3 traffic off your NAT gateway: recommended. A proxy alone isn't enough yet: the nodes pull images
directly.

### Who can reach it

The stack's address is CloudFront's (`https://<id>.cloudfront.net`), on the internet. Every call still needs a
sign-in (Auth0) or the stack's admin key, but anyone can reach the sign-in. To fence it, give `AllowedCidrs`: your
office's or VPN's egress ranges. A CloudFront function then answers every other address with 403, at CloudFront's
edge, before anything reaches the load balancer or the engine:

- People sign in and use memory only from those networks (on the VPN, or in the office). Claude Code on a laptop
  off the VPN gets the 403, which names its address.
- With `AllowedCidrs` the distribution answers IPv4 only (it publishes no IPv6 address), so a laptop on an IPv6
  network still connects over IPv4 and is matched by its IPv4 address. List IPv4 ranges only.
- The stack's own setup (its bootstrap function creates your org through the engine's `/admin`) runs from AWS's
  addresses, not yours: it sends a random pass the function lets through for `POST /admin` only, which still needs
  the stack's admin key. The pass is made again whenever `AllowedCidrs` changes and at each release, kept out of the
  stack's events and API, and stripped before the request reaches the engine. Anyone in your account who may read
  CloudFront functions can read it.
- Nothing else reaches the address: the control plane never calls it (the engine reports out to it), and the
  deployment agent works inside the cluster.
- Change or clear `AllowedCidrs` in a stack update; it takes effect within a few minutes.

A stack reachable only from your network, with no address on the internet at all, isn't offered yet.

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
  `<stack>-<resource>-<suffix>`), attaching only the nine AWS managed policies the template names, and passing them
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

[`launch-policy-own-vpc.json`](launch-policy-own-vpc.json) is the same less every action that makes or changes a VPC,
subnet, route table, route or gateway, for a stack in [your own VPC](#your-own-vpc).

Check a change with `python3 tools/deploy/aws/cloudformation/check-launch-policy.py` (CI runs it): it fails when the
template creates a resource type, or attaches a managed policy, the launch policy doesn't cover, or when the own-VPC
policy isn't exactly the launch policy less the network actions (`--write` remakes it).

## Publishing

```bash
tools/deploy/aws/cloudformation/publish.sh <bucket> memstore/latest/ \
  EngineImage=<account>.dkr.ecr.<region>.amazonaws.com/<repo>:<tag>@sha256:<digest> \
  Auth0Issuer=https://<tenant>/ Auth0ClientIds=<ids> Auth0CliClientId=<id> Auth0CliCallbackPort=<port>
```

This uploads the function's zip (its key carries a hash, so a stack update picks up new code), then the template
with those defaults and the zip's location filled in, and `memstore-own-vpc.yaml` made from it. It prints both
templates' URLs. The bucket must be in the stacks'
region, and both objects must be readable by whoever opens the quick-create link. The quick-create link:

```
https://console.aws.amazon.com/cloudformation/home?region=us-east-1#/stacks/quickcreate
  ?templateURL=<template URL>&stackName=ampup-memory
  &param_ControlPlaneUrl=…&param_Org=…&param_Auth0Org=…&param_AdminEmail=…&param_EnrollmentToken=…
```

## After it's created

- The `LoginCommand` output is the line to run in Claude Code: `/ampup-memory:login <Url> --org <Org>`.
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
- In your own VPC: CloudFront is required (so is the internet gateway it needs); an internal-only install with no
  public URL is not offered yet. Egress through a proxy alone (no route out, no VPC endpoints) isn't either.
