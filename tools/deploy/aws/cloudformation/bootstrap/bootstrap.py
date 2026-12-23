"""The CloudFormation custom resources of memstore.yaml: what the stack does inside its EKS cluster.

One Lambda for every custom resource (and ReachFunction runs its `reach`):

- Custom::Preflight, in a VPC of the buyer's own (VpcId), checks it and its subnets before anything is made in it
  and answers with the subnets the cluster, the ALB and the gateway endpoint go in (`preflight`).
- Custom::ModelCheck, before the cluster is made, calls the chosen model provider once as the engine would (Bedrock's
  Converse, OpenRouter's key endpoint, the gateway's chat completions), so a model the account can't use or a key the
  provider refuses fails the stack within minutes, saying which (`model_check`).
- Custom::ImageRef parses EngineImage (`<repository>[:<tag>]@sha256:<digest>`) into the repository the agent may run
  from and, for an ECR image, that repository's ARN (the agent role's ECR read).
- Custom::KubeBase applies what the engine needs before it has a URL: the storage and ingress classes, the
  namespace, service accounts, generated secrets, the Service, the Ingress (an ALB through EKS Auto Mode) and the
  enrollment Job. It answers with the ALB's hostname, CloudFront's origin. On delete it removes the Ingress first and
  waits for the ALB to go, then the namespace, so the VPC deletes cleanly. The memory bucket is never touched.
- Custom::KubeEngine applies the engine (now that its public URL is known), the deployment agent and the admission
  policy that limits the agent, waits for the engine to be ready, then creates the org through the engine's /admin,
  binds it to its Auth0 Organization and makes the admin its first admin. It also gives whoever launched the stack
  (CloudTrail's CreateStack event says who) read access to the cluster, so `kubectl -n memstore get pods` and
  `logs` work for them. If the engine doesn't come up, the failure reason says why: its pod's state, its last error
  line and the namespace's warnings (the whole picture goes to the log).

It talks to the Kubernetes API as its own role (an EKS access entry) with a presigned STS token, and to the engine
over its public URL with the admin key it generated: the API server's service proxy would drop the Authorization
header. Secrets are generated once and never logged or returned to CloudFormation.
"""

import base64
import concurrent.futures
import hashlib
import ipaddress
import json
import re
import secrets
import socket
import ssl
import time
import traceback
import urllib.error
import urllib.parse
import urllib.request

import boto3
from botocore.signers import RequestSigner

NS = "memstore"
MANAGER = "ampup-memory-cloudformation"
LABELS = {"app.kubernetes.io/managed-by": MANAGER, "app.kubernetes.io/part-of": "ampup-memory"}
DIGEST = re.compile(r"^(?P<repo>[^@\s]+?)(?::(?P<tag>[0-9A-Za-z_][0-9A-Za-z._-]{0,127}))?@sha256:[0-9a-f]{64}$")
ECR = re.compile(r"^(?P<account>\d{12})\.dkr\.ecr(?:-fips)?\.(?P<region>[a-z0-9-]+)\.amazonaws\.com(?:\.cn)?/(?P<name>.+)$")


# --- CloudFormation ------------------------------------------------------------------------------------------------


def handler(event, context):
    kind = event.get("ResourceType", "")
    request = event.get("RequestType", "")
    props = event.get("ResourceProperties", {})
    physical = event.get("PhysicalResourceId") or f"{props.get('ClusterName', 'memstore')}/{kind.split('::')[-1]}"
    print(json.dumps({"resource": kind, "request": request, "logical": event.get("LogicalResourceId")}))
    if "Diagnose" in event:  # aws lambda invoke --payload '{"Diagnose": {...}}': read-only, for support
        return diagnose(event["Diagnose"])
    try:
        deadline = time.time() + context.get_remaining_time_in_millis() / 1000 - 45
        data = {}
        if kind == "Custom::ImageRef":
            data = image_ref(props)
        elif kind == "Custom::Zones":
            data = zones(request, props, event.get("PhysicalResourceId", ""))
            physical = f"zones/{data['A']},{data['B']}" if data else physical
        elif kind == "Custom::ClusterZones":
            data = cluster_zones(request, props, event.get("PhysicalResourceId", ""))
            physical = f"cluster-zones/{data['A']},{data['B']}" if data else physical
        elif kind == "Custom::FenceKey":
            # A new pass for the stack's own /admin calls, hidden from the stack's events and API (NoEcho).
            data = {} if request == "Delete" else {"Key": secrets.token_urlsafe(32)}
            physical = event.get("PhysicalResourceId") or "fence-key"
        elif kind == "Custom::ModelCheck":
            data = model_check(request, props, deadline)
            physical = f"model-check/{props.get('ModelProvider') or 'bedrock'}"
        elif kind == "Custom::Preflight":
            data = preflight(request, props, deadline)
            physical = f"preflight/{props['VpcId']}"
        elif kind == "Custom::KubeBase":
            data = kube_base(request, props, deadline)
        elif kind == "Custom::KubeEngine":
            data = kube_engine(request, props, deadline)
        else:
            raise ValueError(f"unknown resource type {kind}")
        respond(event, "SUCCESS", physical, data, "", no_echo=kind == "Custom::FenceKey")
    except Exception as e:  # always answer, or the stack waits out the service timeout
        traceback.print_exc()
        respond(event, "FAILED", physical, {}, f"{type(e).__name__}: {e}"[:2500])


def respond(event, status, physical, data, reason, no_echo=False):
    body = json.dumps({
        **({"NoEcho": True} if no_echo else {}),
        "Status": status,
        "Reason": reason or "see the function's CloudWatch log",
        "PhysicalResourceId": physical,
        "StackId": event["StackId"],
        "RequestId": event["RequestId"],
        "LogicalResourceId": event["LogicalResourceId"],
        "Data": data,
    }).encode()
    req = urllib.request.Request(event["ResponseURL"], data=body, method="PUT",
                                 headers={"content-type": "", "content-length": str(len(body))})
    for attempt in range(5):
        try:
            urllib.request.urlopen(req, timeout=30).read()
            return
        except Exception:
            traceback.print_exc()
            time.sleep(2 * (attempt + 1))


def zone_cidr(zones, zone, slot):
    """The address range of the endpoint subnet in `slot` (0 or 1) of `zone`: one /24 per zone and slot above the
    cluster's subnets (10.42.0.0-10.42.159.255), so a subnet in another zone never needs one an older subnet holds."""
    return f"10.42.{160 + 2 * zones.index(zone) + slot}.0/24"


def zones(request, props, physical):
    """With a model gateway over PrivateLink, the two zones its endpoint's subnets go in: ones the endpoint service
    covers (an endpoint can only go in a zone its service's load balancer is in, and zone names map to different zones
    in each account). An update keeps each zone the service still covers, in the same slot, so its subnet stays."""
    if request == "Delete":
        return {}
    ec2 = boto3.client("ec2", region_name=props["Region"])
    service = props["EndpointService"].strip()
    try:
        found = ec2.describe_vpc_endpoint_services(ServiceNames=[service])["ServiceDetails"]
    except Exception as e:
        raise ValueError(
            f"ModelGatewayEndpointService {service}: not found in {props['Region']}, or it doesn't allow this "
            f"account yet (allow arn:aws:iam::{props['AccountId']}:root on the endpoint service) - {e}") from None
    covered = set(found[0]["AvailabilityZones"]) if found else set()
    names = [z for z in props["Zones"] if z in covered]
    if len(names) < 2:
        raise ValueError(
            f"the endpoint service {service} is in {', '.join(sorted(covered)) or 'no zone'} of this account's "
            f"zones; its endpoint needs two: add zones to the service's load balancer")
    kept = physical[len("zones/"):].split(",") if physical.startswith("zones/") else []
    slots = [z if z in names else None for z in (kept + [None, None])[:2]]
    spare = [z for z in names if z not in slots]
    slots = [z or spare.pop(0) for z in slots]
    return {"A": slots[0], "B": slots[1],
            "ACidr": zone_cidr(props["Zones"], slots[0], 0), "BCidr": zone_cidr(props["Zones"], slots[1], 1)}


# Zones EKS won't put a cluster's control plane in, by zone ID (the same zone in every account):
# https://docs.aws.amazon.com/eks/latest/userguide/network-reqs.html
EKS_REFUSED = {"use1-az3", "usw1-az2", "cac1-az3"}

# The cluster's first two subnets, by the address ranges the template gives them.
CLUSTER_SUBNETS = ("10.42.0.0/18", "10.42.64.0/18")


def cluster_zones(request, props, physical):
    """The two zones the cluster's subnets go in. A stack that has them keeps them: its last answer, or, the first
    time it asks (a stack made before this resource), the zones its subnets are in. A new stack takes the region's
    first two zones that EKS supports: in some accounts the first two names include one it refuses."""
    if request == "Delete":
        return {}
    if physical.startswith("cluster-zones/"):
        a, b = physical[len("cluster-zones/"):].split(",")
        return {"A": a, "B": b}
    ec2 = boto3.client("ec2", region_name=props["Region"])
    found = ec2.describe_subnets(Filters=[{"Name": "vpc-id", "Values": [props["VpcId"]]},
                                          {"Name": "cidr-block", "Values": list(CLUSTER_SUBNETS)}])["Subnets"]
    have = {s["CidrBlock"]: s["AvailabilityZone"] for s in found}
    if all(c in have for c in CLUSTER_SUBNETS):
        return {"A": have[CLUSTER_SUBNETS[0]], "B": have[CLUSTER_SUBNETS[1]]}
    ids = {z["ZoneName"]: z["ZoneId"] for z in ec2.describe_availability_zones(
        Filters=[{"Name": "zone-type", "Values": ["availability-zone"]}])["AvailabilityZones"]}
    usable = [z for z in props["Zones"] if ids.get(z) and ids[z] not in EKS_REFUSED]
    if len(usable) < 2:
        raise ValueError(f"{props['Region']} has fewer than two zones EKS supports in this account")
    return {"A": usable[0], "B": usable[1]}


# --- the model provider (Custom::ModelCheck) -----------------------------------------------------------------------

MODEL_CHECK_TIMEOUT = 20  # seconds for one call to the provider; a check makes at most a few


def model_check(request, props, deadline):
    """Before the cluster is made: one call to the chosen model provider, as the engine would make it, so a model
    the account can't use or a key the provider refuses fails the stack in a minute, not as an engine alert 25
    minutes later. A refusal fails; anything that isn't one (throttling, a provider's own outage) passes with a line
    in the log, so a passing provider never blocks an install.

    - bedrock: Converse with BedrockModel, one token, as the stack's bootstrap role (the same model access the
      engine's role gets).
    - openrouter: OpenRouter's key endpoint, which costs nothing, then whether Model (if given) is one it offers.
    - gateway: a one-token chat completion with Model at ModelGatewayUrl, with ModelApiKey and ModelGatewayCaCert as
      the engine sends them. Skipped with ModelGatewayEndpointService (PrivateLink: only the VPC reaches it) and in
      the buyer's own VPC, where the gateway's name may resolve to another server from outside it: the key is never
      sent anywhere but where the stack's own nodes would send it (Preflight's reach test tries the gateway from the
      subnets). A redirect is never followed, so the key never goes to another host.

    A stack whose cluster exists already (an update of a running install) isn't checked: the engine is running, and
    its alerts say what its provider refuses."""
    if request == "Delete":
        return {}
    if cluster_exists(props):
        print("model check: the cluster exists already, nothing to check")
        return {"Checked": "no (the install is running)"}
    provider = props.get("ModelProvider") or "bedrock"
    if provider == "bedrock":
        check_bedrock(props, deadline)
    elif provider == "openrouter":
        check_openrouter(props)
    elif provider == "gateway":
        if (props.get("EndpointService") or "").strip():
            print("model check: the gateway is reached through PrivateLink, only from inside the VPC; skipped")
            return {"Checked": "no (PrivateLink gateway)"}
        if (props.get("VpcId") or "").strip():
            print("model check: the gateway is reached from your own VPC, where its name may mean another server "
                  "than from here; skipped (Preflight's reach test tries it from your subnets)")
            return {"Checked": "no (gateway in your own VPC)"}
        check_gateway(props)
    else:
        raise ValueError(f"ModelProvider {provider!r}: bedrock, openrouter or gateway")
    return {"Checked": "yes"}


def cluster_exists(props):
    try:
        boto3.client("eks", region_name=props["Region"]).describe_cluster(name=props["ClusterName"])
        return True
    except Exception as e:
        if aws_code(e) == "ResourceNotFoundException":
            return False
        raise


def check_bedrock(props, deadline):
    model, region = props["BedrockModel"], props["Region"]
    from botocore.config import Config
    client = boto3.client("bedrock-runtime", region_name=region, config=Config(
        connect_timeout=MODEL_CHECK_TIMEOUT, read_timeout=MODEL_CHECK_TIMEOUT, retries={"max_attempts": 2}))
    # The role was made seconds ago: IAM may not yet have it everywhere, so its own refusal is retried a while.
    iam_until = min(deadline, time.time() + 60)
    while True:
        try:
            client.converse(modelId=model, messages=[{"role": "user", "content": [{"text": "Reply with OK."}]}],
                            inferenceConfig={"maxTokens": 1})
            return
        except Exception as e:
            code, said = aws_code(e), aws_message(e)
            if code == "AccessDeniedException" and "not authorized to perform" in said:
                if time.time() < iam_until:
                    time.sleep(10)
                    continue
                raise ValueError(
                    f"the stack's role may not invoke {model} in {region}: an SCP or permissions boundary in this "
                    f"account refuses bedrock:InvokeModel. Allow it for this stack's roles, then launch again. "
                    f"Bedrock said: {said}") from None
            if "use case" in said.lower():  # Anthropic's form, whatever code Bedrock gives it
                raise ValueError(
                    f"this account hasn't submitted Anthropic's use case form for {model} in {region}: submit it in "
                    f"the Bedrock console (Model access), wait about 15 minutes, then launch again. "
                    f"Bedrock said: {said}") from None
            if code == "AccessDeniedException" or (code in ("ValidationException", "ResourceNotFoundException")
                                                     and "access" in said.lower()):
                raise ValueError(
                    f"Bedrock model access for {model} isn't enabled in {region}: turn it on in the Bedrock "
                    f"console (Model access, and for an Anthropic model its use case form), then launch again. "
                    f"Bedrock said: {said}") from None
            if code in ("ValidationException", "ResourceNotFoundException"):
                raise ValueError(
                    f"BedrockModel {model} can't be used in {region}: pick a cross-region inference profile this "
                    f"region offers (the Bedrock console's Cross-region inference page), then launch again. "
                    f"Bedrock said: {said}") from None
            if code in ("ThrottlingException", "ServiceUnavailableException", "ModelNotReadyException",
                        "InternalServerException", "ModelTimeoutException"):
                print(f"model check: Bedrock answered {code} ({said}); the model is there, passing")
                return
            if not code and any(w in type(e).__name__ for w in ("Timeout", "Endpoint", "Connection")):
                raise ValueError(f"Bedrock in {region} didn't answer within {MODEL_CHECK_TIMEOUT}s "
                                       f"({type(e).__name__}: {e}); launch again") from None
            raise


def aws_message(e):
    return getattr(e, "response", {}).get("Error", {}).get("Message", "") or str(e)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """A redirect is answered as it is, never followed: the key is sent only to the host it was given for."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def http(method, url, key="", body=None, context=None):
    """One HTTP call: (status, body text). Raises OSError (URLError, a timeout, TLS) when nothing answered. A
    redirect comes back as its own status: it is never followed, so the key never reaches another host."""
    headers = {"accept": "application/json", "user-agent": "ampup-memory-cloudformation"}
    data = None
    if key:
        headers["authorization"] = f"Bearer {key}"
    if body is not None:
        data = json.dumps(body).encode()
        headers["content-type"] = "application/json"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        opener = urllib.request.build_opener(NoRedirect(), urllib.request.HTTPSHandler(context=context))
        with opener.open(req, timeout=MODEL_CHECK_TIMEOUT) as r:
            return r.status, r.read(65536).decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        with e:
            return e.code, e.read(65536).decode("utf-8", "replace")


def said(text, key):
    """A provider's answer, short and without the key in it (a gateway may echo part of it back)."""
    text = " ".join((text or "").split())
    if key:
        for part in {key, key[:12], key[-8:]}:
            if part == key or len(part) >= 6:
                text = text.replace(part, "***")
    return text[:300]


def stack_key(props):
    arn = props.get("ModelKeySecret")
    if not arn:
        return ""
    return boto3.client("secretsmanager", region_name=props["Region"]).get_secret_value(SecretId=arn)["SecretString"]


OPENROUTER = "https://openrouter.ai/api/v1"


def check_openrouter(props):
    key = stack_key(props)
    try:
        status, text = http("GET", f"{OPENROUTER}/key", key)
    except OSError as e:
        raise ValueError(f"OpenRouter didn't answer ({type(e).__name__}: {e}); launch again") from None
    if status in (401, 403):
        raise ValueError(f"OpenRouter refuses ModelApiKey (HTTP {status}: {said(text, key)}): give a key "
                               "from openrouter.ai/settings/keys, then launch again")
    if status != 200:
        print(f"model check: OpenRouter's key endpoint answered HTTP {status}; passing")
        return
    try:
        remaining = json.loads(text).get("data", {}).get("limit_remaining")
    except ValueError:
        remaining = None
    if remaining is not None and remaining <= 0:
        raise ValueError("ModelApiKey has reached its OpenRouter credit limit: raise the key's limit, then "
                               "launch again")
    model = (props.get("Model") or "").strip()
    if not model or "/" not in model:
        return
    try:
        status, _ = http("GET", f"{OPENROUTER}/models/{urllib.parse.quote(model, safe='/:.-_')}/endpoints")
    except OSError:
        return
    if status == 404:
        raise ValueError(f"OpenRouter has no model {model}: give Model as openrouter.ai/models names it, or "
                               "leave it empty for the engine's defaults, then launch again")


def check_gateway(props):
    base, model = props["ModelGatewayUrl"].rstrip("/"), (props.get("Model") or "").strip()
    url = f"{base}/chat/completions"
    key = stack_key(props)
    context = None
    if base.startswith("https://"):
        context = ssl.create_default_context()
        ca = gateway_ca_pem(props)
        if ca:
            context.load_verify_locations(cadata=ca)
    try:
        status, text = http("POST", url, key, {"model": model, "max_tokens": 1,
                                               "messages": [{"role": "user", "content": "Reply with OK."}]}, context)
    except OSError as e:
        reason = getattr(e, "reason", e)
        if isinstance(reason, ssl.SSLCertVerificationError):
            raise ValueError(
                f"the model gateway's TLS certificate isn't trusted ({reason.verify_message}): give the CA that "
                f"signed it as ModelGatewayCaCert, then launch again") from None
        raise ValueError(
            f"the model gateway at {base} didn't answer ({type(e).__name__}: {reason}): the stack's nodes reach it "
            f"over the internet, so it must answer there (or give ModelGatewayEndpointService), then launch "
            f"again") from None
    if status in (401, 403):
        raise ValueError(
            f"the model gateway at {base} refuses {'ModelApiKey' if key else 'calls without a key (give ModelApiKey)'}"
            f" for {model} (HTTP {status}: {said(text, key)}), then launch again")
    if status == 404 or (status == 400 and model and model in text):
        raise ValueError(
            f"the model gateway at {base} has no model {model} for this key, or the URL isn't its OpenAI-compatible "
            f"base (POST {url} answered HTTP {status}: {said(text, key)}); fix ModelGatewayUrl or Model, then "
            "launch again")
    if 300 <= status < 400:
        raise ValueError(
            f"the model gateway at {base} answered POST {url} with a redirect (HTTP {status}): give "
            "ModelGatewayUrl as the address it answers at itself, then launch again")
    if status >= 300:
        print(f"model check: the gateway answered HTTP {status} ({said(text, key)}); not a refusal, passing")


# --- your own VPC (Custom::Preflight)------------------------------------------------------------------------------

# Zones CloudFront's VPC origins (the ALB's subnets) can't use, by zone id (zone names map to different zones in each
# account). EKS_REFUSED above are the zones EKS won't put a cluster's subnets in.
VPC_ORIGIN_REFUSED_ZONES = {"use1-az3", "usw1-az2", "cac1-az3", "apne1-az3"}
# Free addresses each cluster subnet needs: about 30 pod addresses a node, times 2 nodes for availability, times 2
# while a node is replaced, plus the 16 EKS recommends for its own network interfaces.
CLUSTER_FREE_IPS = 140
ALB_FREE_IPS = 8  # an ALB needs 8 free addresses in each of its subnets
# The reach test joins one subnet at a time, three to four minutes each, inside one run of this function (15 minutes).
REACH_MAX_SUBNETS = 3
REACH_DETACH_SECS = 60  # kept back from the test's time to detach the function again
# An internet address to read network ACLs against (any public address outside the VPC does).
SOME_INTERNET_HOST = ipaddress.ip_address("52.94.0.1")


def ids(text):
    return list(dict.fromkeys(s.strip() for s in (text or "").split(",") if s.strip()))


def aws_code(e):
    return getattr(e, "response", {}).get("Error", {}).get("Code", "")


def preflight(request, props, deadline):
    """Checks the buyer's VPC and subnets before the stack makes anything in them, and lists every problem at once:
    DNS resolution and hostnames on, an internet gateway attached (CloudFront's VPC origin requires one, though
    nothing is routed through it), the cluster's subnets in two or more zones EKS accepts with room for the nodes and
    a default route out that isn't an internet gateway, network ACLs that let HTTPS out and its answers back, a
    PrivateLink gateway's service in two of the subnets' zones, and then (ReachFunction, from inside the subnets) every
    host the install needs. Refuses a stack whose cluster is already in another VPC or other subnets: those can't
    move. Answers with the subnets the cluster, the ALB and the gateway endpoint go in.

    Once the cluster exists (an update), its subnets are fixed and hold its own nodes: free addresses and the reach
    test were checked at install and aren't again, so a later release never fails on them. On delete it makes sure
    the reach test's network interfaces are gone before its function, role and security group are deleted."""
    if request == "Delete":
        reach_cleanup(props, deadline)
        return {}
    region, vpc = props["Region"], props["VpcId"]
    cluster_ids = ids(props["SubnetIds"])
    alb_ids = ids(props.get("AlbSubnetIds")) or cluster_ids
    endpoint_ids = ids(props.get("EndpointSubnetIds")) or cluster_ids
    ec2 = boto3.client("ec2", region_name=region)
    problems, installed = cluster_moves(props, cluster_ids)

    try:
        ec2.describe_vpcs(VpcIds=[vpc])
    except Exception as e:
        if aws_code(e) != "InvalidVpcID.NotFound":
            raise
        raise ValueError(f"VPC {vpc} isn't in {region} of this account") from None
    for attr, key, what in (("enableDnsSupport", "EnableDnsSupport", "DNS resolution"),
                            ("enableDnsHostnames", "EnableDnsHostnames", "DNS hostnames")):
        if not ec2.describe_vpc_attribute(VpcId=vpc, Attribute=attr)[key]["Value"]:
            problems.append(f"turn on {what} for {vpc} (EKS needs it)")
    if not ec2.describe_internet_gateways(
            Filters=[{"Name": "attachment.vpc-id", "Values": [vpc]}])["InternetGateways"]:
        problems.append(f"{vpc} has no internet gateway: CloudFront's VPC origin needs one attached (no route has to "
                        "use it)")

    wanted = list(dict.fromkeys(cluster_ids + alb_ids + endpoint_ids))
    try:
        subnets = {s["SubnetId"]: s for s in ec2.describe_subnets(SubnetIds=wanted)["Subnets"]}
    except Exception as e:
        if aws_code(e) != "InvalidSubnetID.NotFound":
            raise
        raise ValueError(f"a subnet of SubnetIds, AlbSubnetIds or EndpointSubnetIds isn't in {region} of this account "
                         f"({e})") from None
    for sid, s in subnets.items():
        if s["VpcId"] != vpc:
            problems.append(f"{sid} is in {s['VpcId']}, not {vpc}")

    def zones_of(group):
        return {subnets[s]["AvailabilityZoneId"] for s in group}

    if len(zones_of(cluster_ids)) < 2:
        problems.append("SubnetIds must be in two or more zones")
    if len(zones_of(alb_ids)) < 2:
        problems.append("AlbSubnetIds must be in two or more zones")
    if not installed and len(cluster_ids) > REACH_MAX_SUBNETS:
        problems.append(f"SubnetIds has {len(cluster_ids)} subnets; give two or {REACH_MAX_SUBNETS} (one a zone): "
                        "the install tests each from inside before it makes anything, and has time for "
                        f"{REACH_MAX_SUBNETS}")
    for sid in cluster_ids:
        s = subnets[sid]
        if s["AvailabilityZoneId"] in EKS_REFUSED:
            problems.append(f"{sid} is in {s['AvailabilityZone']} ({s['AvailabilityZoneId']}), a zone EKS refuses")
        if not installed and s["AvailableIpAddressCount"] < CLUSTER_FREE_IPS:
            problems.append(f"{sid} has {s['AvailableIpAddressCount']} free addresses; the cluster's subnets need "
                            f"{CLUSTER_FREE_IPS}")
    for sid in alb_ids:
        s = subnets[sid]
        if s["AvailabilityZoneId"] in VPC_ORIGIN_REFUSED_ZONES:
            problems.append(f"{sid} is in {s['AvailabilityZone']} ({s['AvailabilityZoneId']}), a zone CloudFront's "
                            "VPC origins can't use (AlbSubnetIds)")
        if not installed and s["AvailableIpAddressCount"] < ALB_FREE_IPS:
            problems.append(f"{sid} has {s['AvailableIpAddressCount']} free addresses; the load balancer's subnets "
                            f"need {ALB_FREE_IPS}")

    problems += route_problems(ec2, vpc, cluster_ids)
    problems += acl_problems(ec2, vpc, cluster_ids, alb_ids)
    chosen, endpoint_problems = endpoint_subnets(ec2, props, endpoint_ids, subnets)
    problems += endpoint_problems
    if problems:
        raise ValueError("your VPC isn't ready for the stack: " + "; ".join(problems))

    failed = [] if installed else reach_test(props, cluster_ids, deadline)
    if failed:
        raise ValueError("from SubnetIds the install can't reach: " + "; ".join(
            f"{f['host']}:{f['port']} from {f['subnet']} ({f['why']}: {f['error']})" for f in failed) +
            ". Allow them through your NAT, firewall or proxy, or give the AWS ones VPC endpoints")
    return {"SubnetIds": ",".join(cluster_ids), "AlbSubnetIds": ",".join(alb_ids),
            "EndpointSubnetIds": ",".join(chosen)}


def cluster_moves(props, cluster_ids):
    """A stack whose cluster exists already (an update) keeps its VPC and subnets: EKS can't move a cluster.
    Answers (problems, whether the cluster exists)."""
    try:
        found = boto3.client("eks", region_name=props["Region"]).describe_cluster(name=props["ClusterName"])
    except Exception as e:
        if aws_code(e) == "ResourceNotFoundException":
            return [], False
        raise
    config = found["cluster"]["resourcesVpcConfig"]
    if config["vpcId"] != props["VpcId"]:
        return [f"the stack's cluster is in {config['vpcId']}: its VPC can't change (launch a new stack instead)"], True
    if sorted(set(config["subnetIds"])) != sorted(cluster_ids):
        return [f"the stack's cluster is in {','.join(sorted(config['subnetIds']))}: SubnetIds can't change"], True
    return [], True


def route_problems(ec2, vpc, subnet_ids):
    """Each subnet's default route (its own route table's, or the VPC's main one's) must go out through the buyer's
    own path: NAT, transit gateway, VPN or Direct Connect gateway, firewall or appliance (the reach test says whether
    it gets there). One to an internet gateway is a public subnet: the nodes get no public address there, so nothing
    would leave."""
    tables = [t for page in ec2.get_paginator("describe_route_tables").paginate(
        Filters=[{"Name": "vpc-id", "Values": [vpc]}]) for t in page["RouteTables"]]
    main = next((t for t in tables if any(a.get("Main") for a in t.get("Associations", []))), None)
    problems = []
    for sid in subnet_ids:
        table = next((t for t in tables if any(a.get("SubnetId") == sid for a in t.get("Associations", []))), main)
        route = next((r for r in (table or {}).get("Routes", []) if r.get("DestinationCidrBlock") == "0.0.0.0/0"),
                     None)
        if not route:
            problems.append(f"{sid} has no default route (0.0.0.0/0) out: route it through your NAT gateway, transit "
                            "gateway or firewall")
        elif route.get("State") == "blackhole":
            problems.append(f"{sid}'s default route is a blackhole")
        elif route.get("GatewayId", "").startswith("igw-"):
            problems.append(f"{sid} is a public subnet (its default route is the internet gateway): give private "
                            "subnets that go out through your NAT gateway, transit gateway or firewall")
    return problems


def acl_allows(acl, egress, port, host):
    """What a network ACL does with TCP to or from `host` on `port`: its rules in order, the first that matches."""
    for e in sorted((e for e in acl.get("Entries", []) if e["Egress"] == egress and e.get("CidrBlock")),
                    key=lambda e: e["RuleNumber"]):
        if e["Protocol"] not in ("-1", "6"):
            continue
        span = e.get("PortRange")
        if e["Protocol"] == "6" and span and not span["From"] <= port <= span["To"]:
            continue
        if host in ipaddress.ip_network(e["CidrBlock"]):
            return e["RuleAction"] == "allow"
    return False


def acl_problems(ec2, vpc, subnet_ids, alb_ids=()):
    """The cluster's subnets send HTTPS out and take its answers back; the ALB's send CloudFront its answers (TCP
    1024-65535 out, as CloudFront's VPC origins require)."""
    acls = [a for page in ec2.get_paginator("describe_network_acls").paginate(
        Filters=[{"Name": "vpc-id", "Values": [vpc]}]) for a in page["NetworkAcls"]]

    def acl_of(sid):
        return next((a for a in acls if any(x.get("SubnetId") == sid for x in a.get("Associations", []))), None)

    problems = []
    for sid in subnet_ids:
        acl = acl_of(sid)
        if not acl:
            continue
        if not acl_allows(acl, True, 443, SOME_INTERNET_HOST):
            problems.append(f"{sid}'s network ACL ({acl['NetworkAclId']}) doesn't let HTTPS (TCP 443) out")
        if not acl_allows(acl, False, 32768, SOME_INTERNET_HOST):
            problems.append(f"{sid}'s network ACL ({acl['NetworkAclId']}) doesn't let answers back in (TCP "
                            "1024-65535)")
    for sid in alb_ids:
        acl = acl_of(sid)
        if acl and not acl_allows(acl, True, 32768, SOME_INTERNET_HOST):
            problems.append(f"{sid}'s network ACL ({acl['NetworkAclId']}) doesn't let the load balancer answer "
                            "CloudFront (TCP 1024-65535 out)")
    return problems


def endpoint_subnets(ec2, props, candidates, subnets):
    """With a PrivateLink gateway, one subnet in each zone its service covers (two or more), from EndpointSubnetIds
    or else SubnetIds."""
    service = props.get("EndpointService", "").strip()
    if not service:
        return [], []
    try:
        found = ec2.describe_vpc_endpoint_services(ServiceNames=[service])["ServiceDetails"]
    except Exception as e:
        return [], [f"ModelGatewayEndpointService {service}: not found, or it doesn't allow this account yet ({e})"]
    covered = set(found[0]["AvailabilityZones"]) if found else set()
    chosen, zones = [], set()
    for sid in candidates:
        zone = subnets[sid]["AvailabilityZone"]
        if zone in covered and zone not in zones:
            chosen.append(sid)
            zones.add(zone)
    if len(chosen) < 2:
        return [], [f"the endpoint service {service} is in {', '.join(sorted(covered)) or 'no zone'}; the subnets "
                    f"for its endpoint ({'EndpointSubnetIds' if props.get('EndpointSubnetIds') else 'SubnetIds'}) "
                    "must be in two of those"]
    return chosen, []


def reach_targets(props):
    """The hosts the nodes and the engine reach, each with why: (host, port, why)."""
    region = props["Region"]
    out = [(f"api.ecr.{region}.amazonaws.com", 443, "ECR, the images"),
           (f"s3.{region}.amazonaws.com", 443, "S3, image layers and the memory"),
           # The memory's bucket is reached by its own name, which a firewall's exact s3.<region> entry doesn't match.
           # The bucket isn't made yet, so a name of the same shape stands in: S3 answers the handshake for any.
           (f"ampup-memory-preflight.s3.{region}.amazonaws.com", 443,
            f"S3 by a bucket's name, as the memory's bucket is reached: allow *.s3.{region}.amazonaws.com"),
           (f"glue.{region}.amazonaws.com", 443, "AWS Glue, the memory's catalog"),
           (f"sts.{region}.amazonaws.com", 443, "STS"),
           (f"eks.{region}.amazonaws.com", 443, "EKS"),
           (f"eks-auth.{region}.api.aws", 443, "EKS Pod Identity, the engine's role")]
    m = DIGEST.match(props.get("EngineImage", ""))
    if m:
        registry = m.group("repo").split("/")[0]
        out.append((registry, 443, "the engine's image registry"))
        ecr = ECR.match(m.group("repo"))
        if ecr:
            # ECR hands out the pull token and the layers in the image's own region, which isn't always the stack's.
            home = ecr.group("region")
            if home != region:
                out.append((f"api.ecr.{home}.amazonaws.com", 443, "ECR, the engine's image"))
            for r in dict.fromkeys((region, home)):
                out.append((f"prod-{r}-starport-layer-bucket.s3.{r}.amazonaws.com", 443, "ECR image layers"))
    kubectl = props.get("KubectlImage", "").split("/")[0]
    if "." in kubectl:
        out.append((kubectl, 443, "the enrollment Job's image"))
    if props.get("Enroll") == "true":
        out.append((urllib.parse.urlsplit(props["ControlPlaneUrl"]).hostname, 443, "the AmpUp control plane"))
    if props.get("Auth0Issuer"):
        out.append((urllib.parse.urlsplit(props["Auth0Issuer"]).hostname, 443, "sign-in (Auth0)"))
    provider = props.get("ModelProvider")
    if provider == "bedrock":
        out.append((f"bedrock-runtime.{region}.amazonaws.com", 443, "Amazon Bedrock"))
    elif provider == "openrouter":
        out.append(("openrouter.ai", 443, "OpenRouter"))
    elif provider == "gateway" and not props.get("EndpointService"):
        url = urllib.parse.urlsplit(props["ModelGatewayUrl"])
        out.append((url.hostname, url.port or (443 if url.scheme == "https" else 80), "your model gateway"))
    return list(dict.fromkeys(out))


def reach_test(props, subnet_ids, deadline):
    """Runs ReachFunction inside each subnet in turn (an invocation of a function in several subnets runs in only
    one), attached to them only for the test and then detached. It always ends in time for the stack to be answered:
    a subnet there is no time left to join fails the test by name, and nothing here waits past the deadline (a run
    that outlived this function was never answered, and Lambda ran it again during the rollback). Lambda deletes the
    test's network interfaces some minutes after the detach; a delete or rollback waits for them (reach_cleanup)."""
    lam = boto3.client("lambda", region_name=props["Region"])
    fn = props["ReachFunction"]
    targets = [list(t) for t in reach_targets(props)]
    failed = []
    slowest = 0.0
    try:
        for n, sid in enumerate(subnet_ids):
            started = time.time()
            if started + slowest > deadline - REACH_DETACH_SECS:
                raise TimeoutError(
                    f"the reach test ran out of time after {n} of {len(subnet_ids)} subnets (joining one took "
                    f"{int(slowest)} seconds): launch again, with two or {REACH_MAX_SUBNETS} subnets in SubnetIds")
            attach(lam, fn, {"SubnetIds": [sid], "SecurityGroupIds": [props["ReachSecurityGroup"]]},
                   deadline - REACH_DETACH_SECS)
            answer = lam.invoke(FunctionName=fn, Payload=json.dumps({"targets": targets}).encode())
            result = json.loads(answer["Payload"].read())
            if answer.get("FunctionError"):
                raise RuntimeError(f"the reach test failed: {result}")
            failed += [dict(f, subnet=sid) for f in result["failed"]]
            slowest = max(slowest, time.time() - started)
    finally:
        try:
            attach(lam, fn, {"SubnetIds": [], "SecurityGroupIds": []}, deadline)
        except Exception:
            traceback.print_exc()
    return failed


def attach(lam, fn, vpc_config, deadline):
    """Sets ReachFunction's VpcConfig once it isn't mid-update, and waits until the change is done. A role made
    seconds ago may not yet be usable to Lambda: that is retried."""
    def settle():
        while True:
            c = lam.get_function_configuration(FunctionName=fn)
            if c.get("State") != "Pending" and c.get("LastUpdateStatus") != "InProgress":
                if c.get("LastUpdateStatus") == "Failed" or c.get("State") == "Failed":
                    raise RuntimeError(f"the reach test couldn't join the subnets: "
                                       f"{c.get('LastUpdateStatusReason') or c.get('StateReason')}")
                return c
            if time.time() > deadline:
                raise TimeoutError("the reach test took too long to join the subnets")
            time.sleep(5)

    settle()
    for attempt in range(6):
        try:
            lam.update_function_configuration(FunctionName=fn, VpcConfig=vpc_config)
            break
        except Exception as e:
            if aws_code(e) not in ("InvalidParameterValueException", "ResourceConflictException") or attempt == 5:
                raise
            time.sleep(10)
            settle()
    settle()


def reach_interfaces_gone(props, deadline):
    """Waits until no network interface holds the reach test's security group: Lambda deletes them some minutes
    after a detach, with the function's role, which must outlive them."""
    ec2 = boto3.client("ec2", region_name=props["Region"])
    while True:
        left = ec2.describe_network_interfaces(
            Filters=[{"Name": "group-id", "Values": [props["ReachSecurityGroup"]]}])["NetworkInterfaces"]
        if not left:
            return True
        if time.time() > deadline:
            print(f"{len(left)} network interfaces of the reach test are still being deleted")
            return False
        time.sleep(15)


def reach_cleanup(props, deadline):
    """On delete (or rollback): detach ReachFunction if a failed run left it attached, and wait for its network
    interfaces to go before CloudFormation deletes it, its role and its security group."""
    if not props.get("ReachFunction"):
        return
    lam = boto3.client("lambda", region_name=props["Region"])
    try:
        if lam.get_function_configuration(FunctionName=props["ReachFunction"]).get("VpcConfig", {}).get("SubnetIds"):
            attach(lam, props["ReachFunction"], {"SubnetIds": [], "SecurityGroupIds": []}, deadline)
    except Exception as e:
        if aws_code(e) != "ResourceNotFoundException":
            traceback.print_exc()
    reach_interfaces_gone(props, deadline)


def reach(event, context):
    """ReachFunction's handler, inside the buyer's subnets: connects to each target (its name resolved by the VPC's
    DNS, so VPC endpoints count) and completes a TLS handshake naming it, which a firewall that filters by name
    would stop, and says which failed."""
    context_ = ssl.create_default_context()
    context_.check_hostname = False  # only that a TLS handshake with this name gets through (SNI), not whose cert
    context_.verify_mode = ssl.CERT_NONE

    def attempt(t):
        host, port, why = t
        try:
            with socket.create_connection((host, int(port)), timeout=5) as raw:
                if int(port) != 80:
                    raw.settimeout(5)
                    with context_.wrap_socket(raw, server_hostname=host):
                        pass
            return None
        except Exception as e:
            return {"host": host, "port": port, "why": why, "error": f"{type(e).__name__}: {e}"}

    with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
        results = list(pool.map(attempt, event.get("targets", [])))
    return {"failed": [r for r in results if r]}


def image_ref(props):
    image = props["EngineImage"].strip()
    m = DIGEST.match(image)
    if not m:
        raise ValueError(f"EngineImage must be pinned by digest (<repository>[:<tag>]@sha256:<digest>), got {image!r}")
    repo = m["repo"]
    ecr = ECR.match(repo)
    partition = props.get("Partition", "aws")
    if ecr:
        arn = f"arn:{partition}:ecr:{ecr['region']}:{ecr['account']}:repository/{ecr['name']}"
        auth = "ecr"
    else:
        # Not ECR: the agent reads the registry anonymously, and its role reads no repository.
        arn = f"arn:{partition}:ecr:{props['Region']}:{props['AccountId']}:repository/no-ecr-repository"
        auth = "anonymous"
    return {"Repository": repo, "RepositoryArn": arn, "RegistryAuth": auth}


# --- Kubernetes API --------------------------------------------------------------------------------------------------

KINDS = {
    "Namespace": ("/api/v1", "namespaces", False),
    "ServiceAccount": ("/api/v1", "serviceaccounts", True),
    "Secret": ("/api/v1", "secrets", True),
    "ConfigMap": ("/api/v1", "configmaps", True),
    "Service": ("/api/v1", "services", True),
    "PersistentVolumeClaim": ("/api/v1", "persistentvolumeclaims", True),
    "Deployment": ("/apis/apps/v1", "deployments", True),
    "Job": ("/apis/batch/v1", "jobs", True),
    "Role": ("/apis/rbac.authorization.k8s.io/v1", "roles", True),
    "RoleBinding": ("/apis/rbac.authorization.k8s.io/v1", "rolebindings", True),
    "Ingress": ("/apis/networking.k8s.io/v1", "ingresses", True),
    "IngressClass": ("/apis/networking.k8s.io/v1", "ingressclasses", False),
    "IngressClassParams": ("/apis/eks.amazonaws.com/v1", "ingressclassparams", False),
    "StorageClass": ("/apis/storage.k8s.io/v1", "storageclasses", False),
    "ValidatingAdmissionPolicy": ("/apis/admissionregistration.k8s.io/v1", "validatingadmissionpolicies", False),
    "ValidatingAdmissionPolicyBinding": (
        "/apis/admissionregistration.k8s.io/v1", "validatingadmissionpolicybindings", False),
}


class KubeError(Exception):
    def __init__(self, status, body):
        super().__init__(f"{status}: {str(body)[:400]}")
        self.status = status


class Kube:
    def __init__(self, cluster, region):
        self.cluster, self.region = cluster, region
        info = boto3.client("eks", region_name=region).describe_cluster(name=cluster)["cluster"]
        self.endpoint = info["endpoint"]
        ca = base64.b64decode(info["certificateAuthority"]["data"]).decode()
        self.tls = ssl.create_default_context(cadata=ca)
        self.token, self.token_at = None, 0.0

    def _token(self):
        if time.time() - self.token_at > 600:
            session = boto3.session.Session()
            sts = session.client("sts", region_name=self.region)
            signer = RequestSigner(sts.meta.service_model.service_id, self.region, "sts", "v4",
                                   session.get_credentials(), session.events)
            url = signer.generate_presigned_url({
                "method": "GET",
                "url": f"https://sts.{self.region}.amazonaws.com/?Action=GetCallerIdentity&Version=2011-06-15",
                "body": {}, "headers": {"x-k8s-aws-id": self.cluster}, "context": {},
            }, region_name=self.region, expires_in=60, operation_name="")
            self.token = "k8s-aws-v1." + base64.urlsafe_b64encode(url.encode()).decode().rstrip("=")
            self.token_at = time.time()
        return self.token

    def text(self, path, timeout=30):
        req = urllib.request.Request(self.endpoint + path, headers={"authorization": f"Bearer {self._token()}"})
        try:
            with urllib.request.urlopen(req, context=self.tls, timeout=timeout) as r:
                return r.read().decode(errors="replace")
        except urllib.error.HTTPError as e:
            return f"{e.code}: {e.read()[:300]!r}"

    def call(self, method, path, body=None, ctype="application/json"):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(self.endpoint + path, data=data, method=method, headers={
            "authorization": f"Bearer {self._token()}", "content-type": ctype, "accept": "application/json"})
        try:
            with urllib.request.urlopen(req, context=self.tls, timeout=30) as r:
                raw = r.read()
                return r.status, (json.loads(raw) if raw else {})
        except urllib.error.HTTPError as e:
            raw = e.read()
            try:
                payload = json.loads(raw)
            except ValueError:
                payload = raw.decode(errors="replace")
            raise KubeError(e.code, payload) from None

    @staticmethod
    def path(kind, name=None, namespace: str = NS):
        prefix, plural, namespaced = KINDS[kind]
        p = prefix + (f"/namespaces/{namespace}" if namespaced else "") + f"/{plural}"
        return p + (f"/{name}" if name else "")

    def get(self, kind, name, namespace: str = NS):
        try:
            return self.call("GET", self.path(kind, name, namespace))[1]
        except KubeError as e:
            if e.status == 404:
                return None
            raise

    def apply(self, obj):
        """Server-side apply, owned by this stack: creates the object or brings our fields back to this."""
        meta = obj["metadata"]
        meta.setdefault("labels", {}).update(LABELS)
        q = urllib.parse.urlencode({"fieldManager": MANAGER, "force": "true"})
        path = self.path(obj["kind"], meta["name"], meta.get("namespace", NS))
        return self.call("PATCH", f"{path}?{q}", obj, "application/apply-patch+yaml")[1]

    def create_if_absent(self, obj):
        meta = obj["metadata"]
        if self.get(obj["kind"], meta["name"], meta.get("namespace", NS)) is not None:
            return False
        meta.setdefault("labels", {}).update(LABELS)
        try:
            self.call("POST", self.path(obj["kind"], None, meta.get("namespace", NS)), obj)
        except KubeError as e:
            if e.status != 409:
                raise
        return True

    def delete(self, kind, name, namespace: str = NS):
        try:
            self.call("DELETE", self.path(kind, name, namespace), {"propagationPolicy": "Background"})
        except KubeError as e:
            if e.status != 404:
                raise

    def wait_gone(self, kind, name, deadline, namespace: str = NS):
        while self.get(kind, name, namespace) is not None:
            if time.time() > deadline:
                raise TimeoutError(f"{kind} {name} still there")
            time.sleep(10)


def obj(api, kind, name, namespaced=True, **rest):
    o = {"apiVersion": api, "kind": kind, "metadata": {"name": name}}
    if namespaced:
        o["metadata"]["namespace"] = NS
    o.update(rest)
    return o


def secret(name, data):
    return obj("v1", "Secret", name, type="Opaque",
               data={k: base64.b64encode(v.encode()).decode() for k, v in data.items()})


def read_secret(kube, name, key):
    s = kube.get("Secret", name)
    if not s or key not in s.get("data", {}):
        return None
    return base64.b64decode(s["data"][key]).decode()


# --- KubeBase --------------------------------------------------------------------------------------------------------


def kube_base(request, props, deadline):
    kube = Kube(props["ClusterName"], props["Region"])
    if request == "Delete":
        return delete_base(kube, props, deadline)

    # Auto Mode creates no StorageClass or IngressClass of its own: these are the agent's volume and the ALB.
    kube.apply(obj("storage.k8s.io/v1", "StorageClass", "memstore-ebs", namespaced=False,
                   provisioner="ebs.csi.eks.amazonaws.com", volumeBindingMode="WaitForFirstConsumer",
                   reclaimPolicy="Delete", parameters={"type": "gp3", "encrypted": "true"}))
    # Internal: the ALB has no public address. CloudFront reaches it through a VPC origin, and its security group
    # admits only CloudFront's VPC origin service (kube_engine).
    # In the stack's own VPC, the subnets tagged kubernetes.io/role/internal-elb; in yours, AlbSubnets by id.
    params = {"scheme": "internal"}
    if props.get("AlbSubnets"):
        params["subnets"] = {"ids": props["AlbSubnets"].split(",")}
    kube.apply(obj("eks.amazonaws.com/v1", "IngressClassParams", "memstore-alb", namespaced=False, spec=params))
    kube.apply(obj("networking.k8s.io/v1", "IngressClass", "memstore-alb", namespaced=False,
                   spec={"controller": "eks.amazonaws.com/alb", "parameters": {
                       "apiGroup": "eks.amazonaws.com", "kind": "IngressClassParams", "name": "memstore-alb"}}))
    kube.apply(obj("v1", "Namespace", NS, namespaced=False))
    for sa in ("memstore", "memstore-agent", "memstore-enroll"):
        # EKS Pod Identity gives memstore and memstore-agent their roles (the stack's associations): no annotation.
        # The agent and the enrollment Job call the Kubernetes API; the engine never does, so it gets no token.
        kube.apply(obj("v1", "ServiceAccount", sa, automountServiceAccountToken=(sa != "memstore")))

    # Generated once, kept across updates: the operator's admin key (only its hash is in keys.json) and the key the
    # engine seals org secrets and directory snapshots with.
    if read_secret(kube, "memstore-admin", "admin.key") is None:
        key = admin_key(props)
        rows = [{"id": "svc:operator", "sha256": hashlib.sha256(key.encode()).hexdigest(), "user": "svc:operator",
                 "groups": [], "admin": True}]
        kube.create_if_absent(secret("memstore-admin", {"admin.key": key, "keys.json": json.dumps(rows)}))
    kube.create_if_absent(secret("memstore-secret-key", {"AMPUP_MEMORY_SECRET_KEY": secrets.token_hex(32)}))

    kube.apply(obj("v1", "Service", "memstore", spec={
        "selector": {"app": "memstore"},
        "ports": [{"name": "http", "port": 8080, "targetPort": "http"}]}))
    kube.apply(obj("networking.k8s.io/v1", "Ingress", "memstore", metadata={
        "name": "memstore", "namespace": NS, "annotations": {
            "alb.ingress.kubernetes.io/target-type": "ip",
            "alb.ingress.kubernetes.io/healthcheck-path": "/healthz",
            "alb.ingress.kubernetes.io/load-balancer-attributes": "idle_timeout.timeout_seconds=120",
            "alb.ingress.kubernetes.io/security-groups": props["AlbSecurityGroup"],
            "alb.ingress.kubernetes.io/manage-backend-security-group-rules": "true",
        }}, spec={
        "ingressClassName": "memstore-alb",
        "rules": [{"http": {"paths": [{"path": "/", "pathType": "Prefix", "backend": {
            "service": {"name": "memstore", "port": {"name": "http"}}}}]}}]}))

    enroll(kube, props)

    while True:
        check_enrollment(kube, props)
        ing = kube.get("Ingress", "memstore") or {}
        lbs = ing.get("status", {}).get("loadBalancer", {}).get("ingress") or []
        if lbs and lbs[0].get("hostname"):
            host = lbs[0]["hostname"]
            elb = boto3.client("elbv2", region_name=props["Region"])
            arn = next((lb["LoadBalancerArn"] for page in elb.get_paginator("describe_load_balancers").paginate()
                        for lb in page["LoadBalancers"] if lb["DNSName"].lower() == host.lower()), None)
            if arn:
                # Before the Job's pods go (Auto Mode retires their node soon after): a refused token is told
                # here, with the Job's own words, and not later as a Job that failed without saying why.
                wait_enrolled(kube, props, deadline)
                return {"AlbHostname": host, "AlbArn": arn}
        if time.time() > deadline:
            raise TimeoutError("the Ingress has no load balancer yet (kubectl -n memstore describe ingress memstore)")
        time.sleep(10)


def admin_key(props):
    """The operator's admin key, kept in the stack's Secrets Manager secret (where its admins read it)."""
    sm = boto3.client("secretsmanager", region_name=props["Region"])
    value = sm.get_secret_value(SecretId=props["AdminKeySecret"])["SecretString"]
    if not value.startswith("msk_"):
        # The secret was created with a random placeholder: the key is ours, in memstore's key format.
        value = "msk_" + hashlib.sha256(value.encode() + secrets.token_bytes(32)).hexdigest()[:48]
        sm.put_secret_value(SecretId=props["AdminKeySecret"], SecretString=value)
    return value


def enroll(kube, props):
    """Trades the one-time enrollment token for the deployment credential (Secret memstore-deployment), once."""
    token = props.get("EnrollmentToken", "").strip()
    if not token or kube.get("Secret", "memstore-deployment") is not None:
        return
    kube.apply(obj("rbac.authorization.k8s.io/v1", "Role", "memstore-enroll",
                   rules=[{"apiGroups": [""], "resources": ["secrets"], "verbs": ["create"]}]))
    kube.apply(obj("rbac.authorization.k8s.io/v1", "RoleBinding", "memstore-enroll",
                   roleRef={"apiGroup": "rbac.authorization.k8s.io", "kind": "Role", "name": "memstore-enroll"},
                   subjects=[{"kind": "ServiceAccount", "name": "memstore-enroll", "namespace": NS}]))
    kube.delete("Secret", "memstore-enrollment")
    kube.create_if_absent(secret("memstore-enrollment", {"token": token}))
    job = kube.get("Job", "memstore-enroll")
    if job is not None:
        if not job.get("status", {}).get("failed"):
            return  # running, or done: its Secret appears when it is
        kube.delete("Job", "memstore-enroll")
        while kube.get("Job", "memstore-enroll") is not None:
            time.sleep(3)
    nonroot = {"runAsNonRoot": True, "runAsUser": 65532, "runAsGroup": 65532, "allowPrivilegeEscalation": False,
               "readOnlyRootFilesystem": True, "capabilities": {"drop": ["ALL"]}}
    kube.create_if_absent(obj("batch/v1", "Job", "memstore-enroll", spec={
        "backoffLimit": 3,
        "ttlSecondsAfterFinished": 7 * 86400,
        "template": {"metadata": {"labels": {"app": "memstore-enroll"}}, "spec": {
            "serviceAccountName": "memstore-enroll",
            "restartPolicy": "Never",
            "nodeSelector": {"kubernetes.io/arch": "amd64"},
            # The Service is named memstore: its link variables (MEMSTORE_PORT, ...) would read as old settings.
            "enableServiceLinks": False,
            "securityContext": {"fsGroup": 65532, "seccompProfile": {"type": "RuntimeDefault"}},
            "initContainers": [{
                "name": "enroll",
                "image": props["EngineImage"],
                "command": ["/bin/sh", "-c",
                            'exec ampup-memory deployment enroll "$CONTROL_PLANE" "$TOKEN" '
                            "--credential /work/deployment.json"],
                "env": [
                    {"name": "CONTROL_PLANE", "value": props["ControlPlaneUrl"]},
                    {"name": "TOKEN", "valueFrom": {"secretKeyRef": {"name": "memstore-enrollment", "key": "token"}}},
                    {"name": "HOME", "value": "/tmp"},
                ],
                "volumeMounts": [{"name": "work", "mountPath": "/work"}, {"name": "tmp", "mountPath": "/tmp"}],
                "securityContext": nonroot,
                # Its last lines stay in the pod's status, where enrollment_refusal reads why it failed.
                "terminationMessagePolicy": "FallbackToLogsOnError",
            }],
            "containers": [{
                "name": "store",
                "image": props["KubectlImage"],
                "args": ["create", "secret", "generic", "memstore-deployment", "--namespace", NS,
                         "--from-file=deployment.json=/work/deployment.json"],
                "env": [{"name": "HOME", "value": "/tmp"}],
                "volumeMounts": [{"name": "work", "mountPath": "/work"}, {"name": "tmp", "mountPath": "/tmp"}],
                "securityContext": nonroot,
            }],
            "volumes": [{"name": "work", "emptyDir": {"medium": "Memory"}}, {"name": "tmp", "emptyDir": {}}],
        }}}))


def token_given(props):
    """Whether the install was given an enrollment token: KubeBase has the token, KubeEngine only whether it has one."""
    return bool(props.get("EnrollmentToken", "").strip()) or props.get("EnrollmentGiven") == "true"


# `ampup-memory deployment enroll` (crates/memstore/src/deployment.rs) prints `enroll refused (<status>): <error>`.
REFUSED = re.compile(r"enroll refused \((\d{3})[^)]*\)")


def enrollment_refusal(kube, props):
    """Why the enrollment Job gave up, in the buyer's words; None while it hasn't (running, done, or no token). The
    token never appears: the CLI doesn't print it, and only the refusal line of the Job's log is kept."""
    if not token_given(props) or kube.get("Secret", "memstore-deployment") is not None:
        return None
    job = kube.get("Job", "memstore-enroll") or {}
    if not any(c.get("type") == "Failed" and c.get("status") == "True"
               for c in job.get("status", {}).get("conditions", [])):
        return None
    log, ended = "", {}
    try:
        pods = kube.call("GET", f"/api/v1/namespaces/{NS}/pods?labelSelector=app%3Dmemstore-enroll")[1]
        pods = sorted(pods.get("items", []), key=lambda p: p["metadata"].get("creationTimestamp", ""))
        print(json.dumps({"enrollment_pods": [p.get("status") for p in pods[-2:]]}, default=str))
        if pods:
            ended = next((c.get("state", {}).get("terminated") or {} for c in
                          pods[-1].get("status", {}).get("initContainerStatuses", []) if c.get("name") == "enroll"), {})
            # The container's last lines (FallbackToLogsOnError), else its log while the pod is still there.
            log = ended.get("message") or kube.text(
                f"/api/v1/namespaces/{NS}/pods/{pods[-1]['metadata']['name']}/log?container=enroll&tailLines=20",
                timeout=10)
    except Exception as e:
        print(f"the enrollment Job's log is unreadable: {e}")
    print(json.dumps({"enrollment_log": log[-2000:]}))
    m = REFUSED.search(log)
    status = int(m.group(1)) if m else 0
    if status == 401:
        return ("AmpUp's control plane refused this stack's enrollment token: it expired (a Launch stack link works "
                "for 72 hours) or another stack used it already. Get a new link on the Billing page of AmpUp's "
                "console, then update this stack with the new link's EnrollmentToken (or delete it and launch from "
                "the new link)")
    if status == 429:
        return ("AmpUp's control plane is turning away enrollments from this network for a few minutes (too many). "
                "Update the stack again shortly, with the same EnrollmentToken")
    if status:
        line = next((ln for ln in log.splitlines() if "enroll refused" in ln), "")[:300]
        return f"AmpUp's control plane refused the enrollment ({line.strip()})"
    last = next((ln.strip() for ln in reversed(log.splitlines()) if ln.strip()), "")[:300]
    if not last:
        # Its pods are gone (their node was retired), or it ended without a word.
        how = f" ({ended['reason']}, exit code {ended.get('exitCode')})" if ended.get("reason") else ""
        return (f"the enrollment Job failed{how} and left no record of why. Most often its token was refused: "
                "expired (a Launch stack link works for 72 hours) or used by another stack. Get a new link on the "
                "Billing page of AmpUp's console, then update this stack with its EnrollmentToken")
    return f"the enrollment Job couldn't reach AmpUp's control plane from the cluster's subnets: {last}"


def check_enrollment(kube, props):
    """Fails the stack once the enrollment Job has given up, with why."""
    why = enrollment_refusal(kube, props)
    if why:
        raise RuntimeError(f"the install didn't enroll: {why}")


def wait_enrolled(kube, props, deadline):
    """With a token: until the deployment credential's Secret exists, so the stack completes only once enrolled."""
    if not token_given(props):
        return
    while kube.get("Secret", "memstore-deployment") is None:
        check_enrollment(kube, props)
        if kube.get("Job", "memstore-enroll") is None:
            raise RuntimeError("the install isn't enrolled and no enrollment is running: get a new link on the Billing "
                               "page of AmpUp's console, then update this stack with its EnrollmentToken")
        if time.time() > deadline - 15:
            raise TimeoutError("the install didn't enroll in time: the enrollment Job is still trying "
                               "(kubectl -n memstore logs job/memstore-enroll -c enroll)")
        time.sleep(10)


RETIRE_SECS = 180


def retire(kube, props, deadline):
    """
    Tells the control plane this install is going away, so it revokes the deployment rather than listing it stale.
    Best-effort and bounded: a delete never waits on, or fails for, the control plane (an engine image without
    `deployment retire`, a control plane that is down, a credential already revoked). Runs before the namespace,
    which holds the credential, goes.
    """
    if kube.get("Secret", "memstore-deployment") is None:
        print("not enrolled: nothing to retire")
        return
    until = min(deadline, time.time() + RETIRE_SECS)
    # The image the engine runs now (the agent's, after install): the stack's own may predate `retire`.
    live = kube.get("Deployment", "memstore")
    image = props["EngineImage"]
    if live:
        engine = next((c for c in live["spec"]["template"]["spec"]["containers"] if c["name"] == "memstore"), {})
        image = engine.get("image", image)
    nonroot = {"runAsNonRoot": True, "runAsUser": 65532, "runAsGroup": 65532, "allowPrivilegeEscalation": False,
               "readOnlyRootFilesystem": True, "capabilities": {"drop": ["ALL"]}}
    kube.delete("Job", "memstore-retire")
    kube.wait_gone("Job", "memstore-retire", until)
    kube.create_if_absent(obj("batch/v1", "Job", "memstore-retire", spec={
        "backoffLimit": 1,
        "activeDeadlineSeconds": RETIRE_SECS,
        "template": {"metadata": {"labels": {"app": "memstore-retire"}}, "spec": {
            "restartPolicy": "Never",
            "automountServiceAccountToken": False,
            "nodeSelector": {"kubernetes.io/arch": "amd64"},
            "enableServiceLinks": False,
            "securityContext": {"fsGroup": 65532, "seccompProfile": {"type": "RuntimeDefault"}},
            "containers": [{
                "name": "retire",
                "image": image,
                "command": ["ampup-memory", "deployment", "retire", "--credential", "/etc/memstore/deployment.json"],
                "env": [{"name": "HOME", "value": "/tmp"}],
                "volumeMounts": [{"name": "credential", "mountPath": "/etc/memstore", "readOnly": True},
                                 {"name": "tmp", "mountPath": "/tmp"}],
                "securityContext": nonroot,
            }],
            "volumes": [{"name": "credential", "secret": {"secretName": "memstore-deployment", "defaultMode": 0o440}},
                        {"name": "tmp", "emptyDir": {}}],
        }}}))
    while time.time() < until:
        status = (kube.get("Job", "memstore-retire") or {}).get("status", {})
        if status.get("succeeded"):
            print("retired the deployment with the control plane")
            return
        if status.get("failed") or any(c.get("type") == "Failed" for c in status.get("conditions") or []):
            break
        time.sleep(5)
    print("could not retire the deployment (it stays listed until revoked in the console); deleting anyway")


def delete_base(kube, props, deadline):
    try:
        kube.get("Namespace", NS)
    except Exception as e:  # the cluster is gone or unreachable: nothing of ours is left to remove
        print(f"cluster unreachable, nothing to delete: {e}")
        return {}
    try:
        retire(kube, props, deadline)
    except Exception as e:  # never in the delete's way
        print(f"retiring the deployment failed, deleting anyway: {e}")
    # The Ingress first: its finalizer holds it until the ALB and its security groups are gone, which the VPC's
    # deletion needs.
    kube.delete("Ingress", "memstore")
    kube.wait_gone("Ingress", "memstore", deadline)
    kube.delete("Namespace", NS)
    kube.wait_gone("Namespace", NS, deadline)
    for kind, name in (("IngressClass", "memstore-alb"), ("IngressClassParams", "memstore-alb"),
                       ("StorageClass", "memstore-ebs")):
        kube.delete(kind, name)
    return {}


# --- KubeEngine ------------------------------------------------------------------------------------------------------


def engine_env(props, glue_prefix, enrolled=True):
    url = props["PublicUrl"].rstrip("/")
    env = {
        "AMPUP_MEMORY_PLATFORM": "aws",
        "AWS_REGION": props["Region"],
        "S3_BUCKET": props["Bucket"],
        "AMPUP_MEMORY_INDEX_URI": f"s3://{props['Bucket']}/_index",
        "AMPUP_MEMORY_SERVE_BIND": "0.0.0.0",
        "AMPUP_MEMORY_DIRECTORY": "required",
        "AMPUP_MEMORY_CALLER_IDENTITY": "token",
        "AMPUP_MEMORY_API_KEYS": "/secrets/keys/keys.json",
        "AMPUP_MEMORY_PUBLIC_URL": url,
        "AMPUP_MEMORY_TELEMETRY_MIRROR": "/var/lib/memstore/telemetry.jsonl",
        "HOME": "/tmp",
    }
    if enrolled:
        # Not enrolled (no token, no credential): the engine runs as `unenrolled`, sending nothing. Pointed at a
        # credential that isn't there, it would refuse to start.
        env["AMPUP_MEMORY_DEPLOYMENT_CREDENTIAL"] = "/etc/memstore/deployment.json"
    env.update(model_env(props))
    if glue_prefix:
        # Glue's databases are the account's and region's: this install's own names, so it never reads a catalog an
        # earlier install left (which names that install's bucket, and the engine can't read it).
        env["AMPUP_MEMORY_GLUE_DATABASE_PREFIX"] = glue_prefix
    if props.get("Auth0Issuer"):
        env["AMPUP_MEMORY_AUTH0_ISSUER"] = props["Auth0Issuer"]
        for prop, var in (("Auth0ClientIds", "AMPUP_MEMORY_AUTH0_CLIENT_IDS"),
                          ("Auth0CliClientId", "AMPUP_MEMORY_AUTH0_CLI_CLIENT_ID"),
                          ("Auth0CliCallbackPort", "AMPUP_MEMORY_AUTH0_CLI_CALLBACK_PORT")):
            if props.get(prop):
                env[var] = props[prop]
    rows = [{"name": k, "value": v} for k, v in env.items()]
    rows.append({"name": "AMPUP_MEMORY_SECRET_KEY", "valueFrom": {
        "secretKeyRef": {"name": "memstore-secret-key", "key": "AMPUP_MEMORY_SECRET_KEY"}}})
    key_var = MODEL_KEY_VAR.get(props.get("ModelProvider") or "bedrock")
    if key_var and props.get("ModelKeySecret"):
        rows.append({"name": key_var, "valueFrom": {"secretKeyRef": {"name": "memstore-model-key", "key": "key"}}})
    return rows


# Where the key goes, per provider: OpenRouter's own variable, or the one switch's for an OpenAI-compatible gateway.
MODEL_KEY_VAR = {"openrouter": "OPENROUTER_API_KEY", "gateway": "AMPUP_MEMORY_LLM_KEY"}


def model_env(props):
    """Where the engine's models run (the template's ModelProvider). A stack from before the choice is Bedrock's."""
    provider = props.get("ModelProvider") or "bedrock"
    model = (props.get("Model") or "").strip()
    if provider == "bedrock":
        return {"AMPUP_MEMORY_EXTRACT": "bedrock", "AMPUP_MEMORY_EXTRACT_MODEL": props["BedrockModel"]}
    if provider == "openrouter":
        env = {"AMPUP_MEMORY_LLM": "openrouter"}
    elif provider == "gateway":
        # LiteLLM, or any gateway with OpenAI's chat API: one URL and one model for every role.
        env = {"AMPUP_MEMORY_LLM": "openai", "AMPUP_MEMORY_LLM_URL": props["ModelGatewayUrl"].rstrip("/")}
    else:
        raise ValueError(f"ModelProvider {provider!r}: bedrock, openrouter or gateway")
    if model:
        env["AMPUP_MEMORY_LLM_MODEL"] = model
    return env


def model_key(kube, props):
    """Copies the provider's key from the stack's secret into the cluster; its hash, so a new key rolls the engine."""
    arn = props.get("ModelKeySecret")
    if not arn:
        kube.delete("Secret", "memstore-model-key")
        return ""
    sm = boto3.client("secretsmanager", region_name=props["Region"])
    value = sm.get_secret_value(SecretId=arn)["SecretString"]
    kube.apply(secret("memstore-model-key", {"key": value}))
    return hashlib.sha256(value.encode()).hexdigest()[:16]


CA_BUNDLE = "/etc/memstore-ca/ca.pem"
PEM_CERT = re.compile(r"-----BEGIN CERTIFICATE-----(.*?)-----END CERTIFICATE-----", re.S)


def gateway_ca_pem(props):
    """The gateway's own CA certificates (ModelGatewayCaCert), as PEM again: CloudFormation's form may have joined
    their lines with spaces, or dropped the line breaks altogether."""
    text = (props.get("ModelGatewayCaCert") or "").strip()
    if not text:
        return ""
    certs = []
    for body in PEM_CERT.findall(text):
        b64 = re.sub(r"\s+", "", body)
        base64.b64decode(b64, validate=True)  # not base64: the parameter's pattern let a typo through
        certs.append("-----BEGIN CERTIFICATE-----\n"
                     + "\n".join(b64[i:i + 64] for i in range(0, len(b64), 64))
                     + "\n-----END CERTIFICATE-----\n")
    if not certs:
        raise ValueError("ModelGatewayCaCert holds no PEM certificate")
    return "".join(certs)


def public_cas():
    """The public CAs the engine trusts anyway (Mozilla's, as botocore ships them): SSL_CERT_FILE replaces the
    engine's system roots, so the bundle carries them beside the gateway's own CA."""
    try:
        import certifi
        path = certifi.where()
    except ImportError:
        from botocore.httpsession import where
        path = where()
    with open(path) as f:
        return f.read()


def gateway_ca(kube, props):
    """The CA bundle the engine trusts when the gateway has its own CA (a ConfigMap); its hash, so a new CA rolls
    the engine. None given: the ConfigMap goes, and the engine trusts its system roots alone."""
    own = gateway_ca_pem(props)
    if not own:
        kube.delete("ConfigMap", "memstore-ca")
        return ""
    bundle = public_cas().rstrip("\n") + "\n" + own
    kube.apply(obj("v1", "ConfigMap", "memstore-ca", data={"ca.pem": bundle}))
    return hashlib.sha256(own.encode()).hexdigest()[:16]


def gateway_host_aliases(props, deadline=None):
    """With the model gateway reached through PrivateLink: its URL's host name, pointed at the stack's endpoint.

    The engine keeps calling the gateway by its own name (so TLS checks its own certificate), but the name
    resolves to the endpoint's addresses in this VPC. The endpoint's regional name resolves in public DNS, to
    private addresses; it may take a minute to after the endpoint is made.
    """
    dns = (props.get("ModelGatewayEndpointDns") or "").strip()
    if not dns:
        return []
    host = urllib.parse.urlsplit(props["ModelGatewayUrl"]).hostname
    deadline = deadline or time.time() + 120
    while True:
        try:
            ips = sorted({a[4][0] for a in socket.getaddrinfo(dns, 443, socket.AF_INET, socket.SOCK_STREAM)})
            break
        except socket.gaierror:
            if time.time() > deadline:
                raise
            time.sleep(5)
    return [{"ip": ip, "hostnames": [host]} for ip in ips]


def engine_deployment(props, image, glue_prefix, key_hash="", host_aliases=(), enrolled=True, ca_hash=""):
    annotations = {**({"memstore.ampup.ai/model-key": key_hash} if key_hash else {}),
                   **({"memstore.ampup.ai/gateway-ca": ca_hash} if ca_hash else {})}
    env = engine_env(props, glue_prefix, enrolled)
    if ca_hash:
        env.append({"name": "SSL_CERT_FILE", "value": CA_BUNDLE})
    return obj("apps/v1", "Deployment", "memstore", spec={
        "replicas": 1,
        "revisionHistoryLimit": 3,
        "strategy": {"type": "RollingUpdate", "rollingUpdate": {"maxSurge": 1, "maxUnavailable": 0}},
        "progressDeadlineSeconds": 900,
        "selector": {"matchLabels": {"app": "memstore"}},
        "template": {"metadata": {"labels": {"app": "memstore"},
                                  **({"annotations": annotations} if annotations else {})},
                     "spec": {
            "serviceAccountName": "memstore",
            "terminationGracePeriodSeconds": 130,
            "nodeSelector": {"kubernetes.io/arch": "amd64"},
            # The Service is named memstore: its link variables (MEMSTORE_PORT, ...) would read as old settings.
            "enableServiceLinks": False,
            **({"hostAliases": list(host_aliases)} if host_aliases else {}),
            "securityContext": {"runAsNonRoot": True, "runAsUser": 65532, "runAsGroup": 65532, "fsGroup": 65532,
                                "seccompProfile": {"type": "RuntimeDefault"}},
            "containers": [{
                "name": "memstore",
                "image": image,
                "args": ["serve", "org", "8080"],
                "ports": [{"name": "http", "containerPort": 8080}],
                "env": env,
                "readinessProbe": {"httpGet": {"path": "/ready", "port": "http"}, "periodSeconds": 5,
                                   "timeoutSeconds": 5, "failureThreshold": 6},
                "livenessProbe": {"httpGet": {"path": "/health", "port": "http"}, "initialDelaySeconds": 60,
                                  "periodSeconds": 30, "timeoutSeconds": 5, "failureThreshold": 3},
                "lifecycle": {"preStop": {"exec": {"command": ["/bin/sh", "-c", "sleep 5"]}}},
                "resources": {"requests": {"cpu": "1", "memory": "2Gi"}, "limits": {"memory": "6Gi"}},
                "volumeMounts": [
                    {"name": "keys", "mountPath": "/secrets/keys", "readOnly": True},
                    {"name": "deployment-credential", "mountPath": "/etc/memstore", "readOnly": True},
                    {"name": "deployment", "mountPath": "/var/lib/memstore"},
                    {"name": "tmp", "mountPath": "/tmp"},
                    *([{"name": "gateway-ca", "mountPath": "/etc/memstore-ca", "readOnly": True}] if ca_hash else []),
                ],
                "securityContext": {"allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                                    "capabilities": {"drop": ["ALL"]}},
            }],
            "volumes": [
                {"name": "keys", "secret": {"secretName": "memstore-admin",
                                            "items": [{"key": "keys.json", "path": "keys.json"}]}},
                # Optional: the engine serves before enrollment finishes, and reports once the Secret appears.
                {"name": "deployment-credential", "secret": {"secretName": "memstore-deployment",
                                                             "defaultMode": 0o440, "optional": True}},
                {"name": "deployment", "emptyDir": {}},
                {"name": "tmp", "emptyDir": {}},
                *([{"name": "gateway-ca", "configMap": {"name": "memstore-ca"}}] if ca_hash else []),
            ],
        }}})


def agent_objects(props, image):
    repo = props["Repository"]
    role = obj("rbac.authorization.k8s.io/v1", "Role", "memstore-agent", rules=[{
        "apiGroups": ["apps"], "resources": ["deployments"], "resourceNames": ["memstore"],
        "verbs": ["get", "patch"]}, {
        # rotate_key writes the new deployment key here (the engine and the agent read it from their read-only
        # mounts): this one Secret, patch only, and agent_credential_policy lets the patch change the key alone.
        "apiGroups": [""], "resources": ["secrets"], "resourceNames": ["memstore-deployment"],
        "verbs": ["patch"]}])
    binding = obj("rbac.authorization.k8s.io/v1", "RoleBinding", "memstore-agent",
                  roleRef={"apiGroup": "rbac.authorization.k8s.io", "kind": "Role", "name": "memstore-agent"},
                  subjects=[{"kind": "ServiceAccount", "name": "memstore-agent", "namespace": NS}])
    pvc = obj("v1", "PersistentVolumeClaim", "memstore-agent-state", spec={
        "accessModes": ["ReadWriteOnce"], "storageClassName": "memstore-ebs",
        "resources": {"requests": {"storage": "1Gi"}}})
    env = {
        "AMPUP_MEMORY_DEPLOYMENT_CREDENTIAL": "/etc/memstore/deployment.json",
        # The credential's Secret: a rotation keeps the new key on the state volume, then writes it here.
        "AMPUP_MEMORY_AGENT_CREDENTIAL_SECRET": "memstore-deployment",
        "AMPUP_MEMORY_AGENT_STATE": "/var/lib/memstore-agent/agent.state.json",
        "AMPUP_MEMORY_AGENT_IMAGE_REPOSITORY": repo,
        "AMPUP_MEMORY_AGENT_DEPLOYMENT": "memstore",
        "AMPUP_MEMORY_AGENT_CONTAINER": "memstore",
        "AMPUP_MEMORY_AGENT_HEALTH_URL": f"http://memstore.{NS}.svc:8080/healthz",
        "AMPUP_MEMORY_AGENT_ENGINE_URL": f"http://memstore.{NS}.svc:8080",
        "AMPUP_MEMORY_AGENT_ADMIN_KEY_FILE": "/etc/memstore-admin/admin.key",
        "AMPUP_MEMORY_AGENT_REGISTRY_AUTH": props["RegistryAuth"],
        # No signing key for this registry yet: images are applied without a signature check (the agent warns).
        "AMPUP_MEMORY_AGENT_ALLOW_UNSIGNED": "1",
        "AWS_REGION": props["Region"],
        "HOME": "/tmp",
    }
    deployment = obj("apps/v1", "Deployment", "memstore-agent", spec={
        "replicas": 1,
        "revisionHistoryLimit": 2,
        "strategy": {"type": "Recreate"},
        "selector": {"matchLabels": {"app": "memstore-agent"}},
        "template": {"metadata": {"labels": {"app": "memstore-agent"}}, "spec": {
            "serviceAccountName": "memstore-agent",
            "nodeSelector": {"kubernetes.io/arch": "amd64"},
            # The Service is named memstore: its link variables (MEMSTORE_PORT, ...) would read as old settings.
            "enableServiceLinks": False,
            "securityContext": {"runAsNonRoot": True, "runAsUser": 65532, "runAsGroup": 65532, "fsGroup": 65532,
                                "seccompProfile": {"type": "RuntimeDefault"}},
            "containers": [{
                "name": "agent",
                # The same binary, pinned at install: the agent never changes its own image.
                "image": image,
                "args": ["agent"],
                "env": [{"name": k, "value": v} for k, v in env.items()],
                "volumeMounts": [
                    {"name": "credential", "mountPath": "/etc/memstore", "readOnly": True},
                    {"name": "admin", "mountPath": "/etc/memstore-admin", "readOnly": True},
                    {"name": "state", "mountPath": "/var/lib/memstore-agent"},
                    {"name": "tmp", "mountPath": "/tmp"},
                ],
                "securityContext": {"allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                                    "capabilities": {"drop": ["ALL"]}},
                "resources": {"requests": {"cpu": "10m", "memory": "32Mi"}, "limits": {"memory": "256Mi"}},
            }],
            "volumes": [
                # Waits for enrollment: the pod starts once the credential's Secret exists.
                {"name": "credential", "secret": {"secretName": "memstore-deployment", "defaultMode": 0o440}},
                {"name": "admin", "secret": {"secretName": "memstore-admin", "defaultMode": 0o440,
                                             "items": [{"key": "admin.key", "path": "admin.key"}]}},
                {"name": "state", "persistentVolumeClaim": {"claimName": "memstore-agent-state"}},
                {"name": "tmp", "emptyDir": {}},
            ],
        }}})
    return [role, binding, pvc, deployment] + agent_policy(repo) + agent_credential_policy()


# The data key of memstore-deployment a rotation writes the new key to (`Credential::key_file`: beside deployment.json
# in the mount, it replaces the key in it), and the shape of its value: an Ed25519 private key's 44 characters of
# base64. Data is typed bytes but reaches CEL as the API's base64 text (seen on 1.32), so either form is taken.
KEY_DATA = "deployment.key"
KEY_DATA_SHAPES = ("^[A-Za-z0-9+/]{59}=$", "^[A-Za-z0-9+/]{43}=$")


def agent_credential_policy():
    """What the agent may change of the Secret memstore-deployment: the key in deployment.key, nothing else.

    CEL sees a Secret's data as the API's base64 text and can't decode it, so the credential's fields can't be compared
    inside deployment.json. The rotated key goes to a data key of its own instead (deployment.key, which every reader
    of the mount takes over the key in deployment.json), and every other data key, deployment.json with the control
    plane, the deployment's id and the pinned control-plane key in it, must stay byte for byte as it was. No key may be
    added but that one, or removed, and the type and metadata may not change. The agent's Role grants patch on this
    Secret only (no create, delete, get or list).
    """
    variables = [
        ("newData", "has(object.data) ? object.data : {}"),
        ("oldData", "has(oldObject.data) ? oldObject.data : {}"),
    ]
    validations = [
        (f'request.operation == "UPDATE" && object.metadata.namespace == "{NS}" && '
         'object.metadata.name == "memstore-deployment"',
         "the agent may only update the Secret memstore-deployment"),
        (" && ".join(f"(has(object.metadata.{f}) ? object.metadata.{f} : {e}) == "
                     f"(has(oldObject.metadata.{f}) ? oldObject.metadata.{f} : {e})"
                     for f, e in (("labels", "{}"), ("annotations", "{}"), ("finalizers", "[]"),
                                  ("ownerReferences", "[]"))),
         "the agent may not change the Secret's metadata"),
        ('(has(object.type) ? object.type : "") == (has(oldObject.type) ? oldObject.type : "") && '
         "has(object.immutable) == has(oldObject.immutable) && "
         "(!has(object.immutable) || object.immutable == oldObject.immutable)",
         "the agent may not change the Secret's type"),
        (f'variables.oldData.all(d, d == "{KEY_DATA}" || (d in variables.newData && '
         "variables.newData[d] == variables.oldData[d])) && "
         f'variables.newData.all(d, d == "{KEY_DATA}" || d in variables.oldData)',
         f"the agent may change only {KEY_DATA} of the Secret"),
        (f'"{KEY_DATA}" in variables.newData && ('
         + " || ".join(f'string(variables.newData["{KEY_DATA}"]).matches("{p}")' for p in KEY_DATA_SHAPES) + ")",
         f"{KEY_DATA} holds a deployment key"),
    ]
    policy = obj("admissionregistration.k8s.io/v1", "ValidatingAdmissionPolicy", "memstore-agent-credential",
                 namespaced=False, spec={
                     "failurePolicy": "Fail",
                     "matchConstraints": {"resourceRules": [{
                         "apiGroups": [""], "apiVersions": ["v1"], "operations": ["CREATE", "UPDATE", "DELETE"],
                         "resources": ["secrets"], "resourceNames": ["memstore-deployment"]}]},
                     "matchConditions": [{
                         "name": "from-the-agent",
                         "expression": f'request.userInfo.username == "system:serviceaccount:{NS}:memstore-agent"'}],
                     "variables": [{"name": n, "expression": e} for n, e in variables],
                     "validations": [{"expression": e, "message": m} for e, m in validations],
                 })
    binding = obj("admissionregistration.k8s.io/v1", "ValidatingAdmissionPolicyBinding", "memstore-agent-credential",
                  namespaced=False, spec={"policyName": "memstore-agent-credential", "validationActions": ["Deny"]})
    return [policy, binding]


def agent_policy(repo):
    """tools/deploy/agent/k8s/agent.yaml's ValidatingAdmissionPolicy, for this namespace and repository."""
    pattern = "^" + re.escape(repo) + "(:[0-9A-Za-z][0-9A-Za-z._-]{0,63})?@sha256:[0-9a-f]{64}$"
    cel = pattern.replace("\\", "\\\\")
    meta_fields = ('["annotations", "creationTimestamp", "deletionGracePeriodSeconds", "deletionTimestamp", '
                   '"finalizers", "generateName", "labels", "name", "namespace", "ownerReferences", "selfLink", "uid"]')
    pod_fields = [
        "activeDeadlineSeconds", "affinity", "automountServiceAccountToken", "dnsConfig", "dnsPolicy",
        "enableServiceLinks", "ephemeralContainers", "hostAliases", "hostIPC", "hostNetwork", "hostPID", "hostUsers",
        "hostname", "hostnameOverride", "imagePullSecrets", "initContainers", "nodeName", "nodeSelector", "os",
        "overhead", "preemptionPolicy", "priority", "priorityClassName", "readinessGates", "resourceClaims",
        "resources", "restartPolicy", "runtimeClassName", "schedulerName", "schedulingGates", "securityContext",
        "serviceAccount", "serviceAccountName", "setHostnameAsFQDN", "shareProcessNamespace", "subdomain",
        "terminationGracePeriodSeconds", "tolerations", "topologySpreadConstraints", "volumes", "workloadRef"]
    container_fields = [
        "args", "command", "envFrom", "imagePullPolicy", "lifecycle", "livenessProbe", "name", "ports",
        "readinessProbe", "resizePolicy", "resources", "restartPolicy", "restartPolicyRules", "securityContext",
        "startupProbe", "stdin", "stdinOnce", "terminationMessagePath", "terminationMessagePolicy", "tty",
        "volumeDevices", "volumeMounts", "workingDir"]
    q = lambda xs: "[" + ", ".join(f'"{x}"' for x in xs) + "]"  # noqa: E731
    same = lambda new, old: (f"(f in {new}) == (f in {old}) && (!(f in {new}) || {new}[f] == {old}[f])")  # noqa: E731
    validations = [
        (f'request.operation == "UPDATE" && (!has(request.subResource) || request.subResource == "") && '
         f'object.metadata.namespace == "{NS}" && object.metadata.name == "memstore"',
         "the agent may only update the memstore Deployment itself"),
        (f"variables.objectMetaFields.all(f, {same('object.metadata', 'oldObject.metadata')})",
         "the agent may not change the Deployment's metadata (labels, annotations, owners, finalizers)"),
        (q(["minReadySeconds", "paused", "progressDeadlineSeconds", "replicas", "revisionHistoryLimit", "selector",
            "strategy"]) + f".all(f, {same('object.spec', 'oldObject.spec')})",
         "the agent may not change the Deployment's spec beyond its pod template"),
        ('variables.objectMetaFields.filter(f, f != "annotations").all(f, '
         + same("object.spec.template.metadata", "oldObject.spec.template.metadata") + ")",
         "the agent may not change the pod template's labels or other metadata"),
        ('variables.newAnn.all(k, k == "kubectl.kubernetes.io/restartedAt" || (k in variables.oldAnn && '
         'variables.oldAnn[k] == variables.newAnn[k])) && variables.oldAnn.all(k, '
         'k == "kubectl.kubernetes.io/restartedAt" || k in variables.newAnn)',
         "of the pod template's annotations the agent may change only restartedAt"),
        (q(pod_fields) + f".all(f, {same('variables.newPod', 'variables.oldPod')})",
         "the agent may not change the pod's service account, volumes, init containers, security context or "
         "placement"),
        ('size(variables.newPod.containers) == size(variables.oldPod.containers) && '
         'variables.newPod.containers.all(c, c.name == "memstore" || c in variables.oldPod.containers) && '
         'size(variables.engine) == 1 && size(variables.was) == 1',
         "the agent may change only the memstore container"),
        (q(container_fields) + f".all(f, {same('variables.engine[0]', 'variables.was[0]')})",
         "of the memstore container the agent may change only its image and allowed environment settings"),
        ('variables.newEnv.filter(v, !v.name.startsWith("MEMSTORE_FLAG_") && !(v.name in variables.embedVars)) == '
         'variables.oldEnv.filter(v, !v.name.startsWith("MEMSTORE_FLAG_") && !(v.name in variables.embedVars))',
         "the agent may change only feature flags and explicitly allowed embedding settings"),
        ("variables.newEmbed == variables.oldEmbed",
         "embedding changes are not allowed on this install"),
        ('("env" in variables.engine[0] ? variables.engine[0].env : []).all(v, !v.name.startsWith("MEMSTORE_FLAG_") '
         '|| (v.name.matches("^MEMSTORE_FLAG_[A-Z][A-Z0-9_]{0,47}$") && "value" in v && v.value in ["0", "1"] && '
         '!("valueFrom" in v)))',
         "a flag variable is MEMSTORE_FLAG_<NAME> with the literal value 0 or 1"),
        (f'variables.engine[0].image == variables.was[0].image || variables.engine[0].image.matches("{cel}")',
         f"the engine image must come from {repo}, pinned by digest"),
    ]
    variables = [
        ("embedVars", '["MEMSTORE_EMBED", "MEMSTORE_EMBED_MODEL", "MEMSTORE_EMBED_DIMS"]'),
        ("newPod", "object.spec.template.spec"),
        ("oldPod", "oldObject.spec.template.spec"),
        ("engine", 'object.spec.template.spec.containers.filter(c, c.name == "memstore")'),
        ("was", 'oldObject.spec.template.spec.containers.filter(c, c.name == "memstore")'),
        ("newEnv", "has(variables.engine[0].env) ? variables.engine[0].env : []"),
        ("oldEnv", "has(variables.was[0].env) ? variables.was[0].env : []"),
        ("newEmbed", "variables.newEnv.filter(v, v.name in variables.embedVars)"),
        ("oldEmbed", "variables.oldEnv.filter(v, v.name in variables.embedVars)"),
        ("newAnn", "has(object.spec.template.metadata.annotations) ? object.spec.template.metadata.annotations : {}"),
        ("oldAnn", "has(oldObject.spec.template.metadata.annotations) ? "
                   "oldObject.spec.template.metadata.annotations : {}"),
        ("objectMetaFields", meta_fields),
    ]
    policy = obj("admissionregistration.k8s.io/v1", "ValidatingAdmissionPolicy", "memstore-agent-limits",
                 namespaced=False, spec={
                     "failurePolicy": "Fail",
                     "matchConstraints": {"resourceRules": [{
                         "apiGroups": ["apps"], "apiVersions": ["v1"], "operations": ["CREATE", "UPDATE", "DELETE"],
                         "resources": ["deployments", "deployments/scale", "deployments/status"]}]},
                     "matchConditions": [{
                         "name": "from-the-agent",
                         "expression": f'request.userInfo.username == "system:serviceaccount:{NS}:memstore-agent"'}],
                     "variables": [{"name": n, "expression": e} for n, e in variables],
                     "validations": [{"expression": e, "message": m} for e, m in validations],
                 })
    binding = obj("admissionregistration.k8s.io/v1", "ValidatingAdmissionPolicyBinding", "memstore-agent-limits",
                  namespaced=False, spec={"policyName": "memstore-agent-limits", "validationActions": ["Deny"]})
    return [policy, binding]


def kube_engine(request, props, deadline):
    if request == "Delete":
        try:
            cloudfront_ingress(props, "revoke")
        except Exception as e:
            print(f"no CloudFront rule to revoke: {e}")
        try:
            kube = Kube(props["ClusterName"], props["Region"])
            for name in ("memstore-agent-limits", "memstore-agent-credential"):
                for kind in ("ValidatingAdmissionPolicyBinding", "ValidatingAdmissionPolicy"):
                    kube.delete(kind, name)
        except Exception as e:
            print(f"nothing to delete: {e}")
        return {}
    kube = Kube(props["ClusterName"], props["Region"])
    cloudfront_ingress(props, "authorize")
    # The engine's image is the stack's only at install: after that it is the agent's (the control plane's desired
    # state), so an update keeps whatever image runs now.
    live = kube.get("Deployment", "memstore")
    image, glue_prefix = props["EngineImage"], props.get("GlueDatabasePrefix", "")
    if live:
        engine = next((c for c in live["spec"]["template"]["spec"]["containers"] if c["name"] == "memstore"), {})
        image = engine.get("image", image)
        # The catalog's names are fixed at install: an install made before prefixes keeps its unprefixed databases.
        glue_prefix = next((v.get("value", "") for v in engine.get("env", [])
                            if v["name"] == "AMPUP_MEMORY_GLUE_DATABASE_PREFIX"), "")
    # Enrolled, or about to be: the token's Job (KubeBase) writes the credential's Secret, which the engine reads
    # once it is there (until then it restarts). Neither: the engine runs unenrolled.
    enrolled = props.get("EnrollmentGiven") != "false" or kube.get("Secret", "memstore-deployment") is not None
    kube.apply(engine_deployment(props, image, glue_prefix, model_key(kube, props), gateway_host_aliases(props),
                                 enrolled, gateway_ca(kube, props)))
    for o in agent_objects(props, props["EngineImage"]):
        kube.apply(o)
    access = launcher_access(props)

    url = props["PublicUrl"].rstrip("/")
    admin_key = read_secret(kube, "memstore-admin", "admin.key")
    wait_ready(kube, deadline, access, props)
    wait_enrolled(kube, props, deadline)

    org, admin, auth0_org = props["Org"], props["AdminEmail"], props.get("Auth0Org", "")
    done = []
    fence = props.get("FenceKey", "")
    status, body = admin_op(url, admin_key, {"op": "create_org", "org": org, "admin": admin}, deadline, fence)
    if status == 200:
        done.append("org created")
    elif "exist" in json.dumps(body).lower():
        status, body = admin_op(url, admin_key, {"op": "add_member", "org": org, "user": admin, "role": "admin"},
                                deadline, fence)
        if status != 200 and "already" not in json.dumps(body).lower():
            raise RuntimeError(f"add_member {admin}: {status} {body}")
        done.append("org existed")
    else:
        raise RuntimeError(f"create_org {org}: {status} {body}")
    if auth0_org:
        status, body = admin_op(url, admin_key, {"op": "set_auth0_org", "org": org, "auth0_org": auth0_org}, deadline,
                                fence)
        if status != 200:
            raise RuntimeError(f"set_auth0_org {org} {auth0_org}: {status} {body}")
        done.append("bound to its Auth0 Organization")
    print(json.dumps({"org": org, "done": done}))
    return {"Url": url, "KubectlAccess": access}


# The engine's container has crashed this many times: it won't come up by waiting (each restart waits longer).
CRASHES = 3


def wait_ready(kube, deadline, access, props=None):
    """Until the engine's Deployment has a ready replica. Fails at the deadline, or sooner once the engine keeps
    crashing or its enrollment was refused, with why in the reason."""
    while True:
        if props is not None:
            check_enrollment(kube, props)
        d = kube.get("Deployment", "memstore") or {}
        if d.get("status", {}).get("readyReplicas", 0) >= 1:
            return
        crashing = False
        try:
            pods = kube.call("GET", f"/api/v1/namespaces/{NS}/pods?labelSelector=app%3Dmemstore")[1].get("items", [])
            crashing = any(c.get("name") == "memstore" and c.get("restartCount", 0) >= CRASHES
                           and (c.get("lastState", {}).get("terminated") or {}).get("exitCode", 0) != 0
                           for p in pods for c in p.get("status", {}).get("containerStatuses", []))
        except Exception as e:
            print(f"pods unreadable: {e}")
        if crashing or time.time() > deadline - 30:  # room for the diagnosis below
            what = "keeps crashing" if crashing else "isn't ready"
            raise TimeoutError(f"the engine {what}: {why_not_ready(kube)} [{access}]")
        time.sleep(10)


def why_not_ready(kube, tail=40):
    """The engine's pod state, its last error line and the namespace's warnings, short enough for CloudFormation's
    failure reason. The whole picture (each line of the engine's log) is printed to the function's log. Never
    raises: a diagnosis that fails says so instead."""
    try:
        pods = kube.call("GET", f"/api/v1/namespaces/{NS}/pods?labelSelector=app%3Dmemstore")[1].get("items", [])
        logs = {}
        for p in pods[:1]:
            name = p["metadata"]["name"]
            logs[name] = kube.text(f"/api/v1/namespaces/{NS}/pods/{name}/log?container=memstore&tailLines={tail}",
                                   timeout=10)
            if "Error:" not in logs[name]:  # restarted and starting again: the crashed run's log says why
                logs[name] = kube.text(f"/api/v1/namespaces/{NS}/pods/{name}/log?container=memstore&previous=true"
                                       f"&tailLines={tail}", timeout=10)
        events = kube.call("GET", f"/api/v1/namespaces/{NS}/events")[1].get("items", [])
        print(json.dumps({"engine_pods": [p.get("status") for p in pods], "engine_logs": logs,
                          "events": [f"{e.get('type')} {e['involvedObject']['kind']}/{e['involvedObject']['name']} "
                                     f"{e.get('reason')}: {e.get('message')}" for e in events[-40:]]}, default=str))
        return summarize(pods, logs, events)
    except Exception as e:
        traceback.print_exc()
        return f"the pods couldn't be read ({type(e).__name__}: {str(e)[:150]})"


def summarize(pods, logs, events):
    """`why_not_ready`'s reason from what the Kubernetes API returned (pods, {pod: log text}, events)."""
    if not pods:
        parts = ["no engine pod"]
    else:
        p = pods[0]
        st = p.get("status", {})
        c = next((c for c in st.get("containerStatuses", []) if c.get("name") == "memstore"), {})
        state = c.get("state", {})
        if "waiting" in state:
            now = state["waiting"].get("reason", "waiting")
        elif "terminated" in state:
            now = f"terminated ({state['terminated'].get('reason')})"
        elif "running" in state:
            now = "running, not ready"
        else:
            now = st.get("phase", "?")
        last = (c.get("lastState", {}).get("terminated") or {})
        parts = [f"pod {st.get('phase', '?')}, container {now}, {c.get('restartCount', 0)} restarts"
                 + (f", last exit {last.get('exitCode')}" if last else "")]
        line = error_line(logs.get(p["metadata"]["name"], ""))
        if line:
            parts.append(f"log: {line}")
    warnings, seen = [], set()
    for e in reversed(events):
        key = (e.get("reason"), e.get("involvedObject", {}).get("name"))
        if e.get("type") == "Warning" and key not in seen and e.get("reason") != "BackOff":
            seen.add(key)
            warnings.append(f"{e.get('reason')}: {str(e.get('message'))[:120]}")
    if warnings:
        parts.append("events: " + "; ".join(warnings[:2]))
    return ". ".join(parts)[:700]


def error_line(log, room=420):
    """The engine log's error, shortened: its `Error:` line (or its last line), with an AWS error's code and message
    put first, since the request context before them runs to a kilobyte."""
    lines = [ln.strip() for ln in log.splitlines() if ln.strip()]
    if not lines:
        return ""
    line = next((ln for ln in lines if ln.startswith("Error:")), lines[-1])
    m = re.search(r'code: "([^"]+)", message: "((?:[^"\\]|\\.)*)"', line)
    if m:
        msg = m[2].replace('\\"', '"')
        return f"{m[1]}: {msg}"[:room]
    return line[:room]


def launcher_access(props):
    """Read access to the cluster (EKS's view policy) for whoever launched the stack, so the commands a failure
    names work for them: CloudTrail's CreateStack event for this stack says who. Best effort: the install never
    fails on it, and the answer says what was done."""
    stack_id, region = props.get("StackId", ""), props["Region"]
    if not stack_id:
        return "kubectl access: not attempted (no stack id)"
    try:
        trail = boto3.client("cloudtrail", region_name=region)
        principal = None
        for _ in range(3):  # CloudTrail's history lags a few minutes behind
            events = [e for page in trail.get_paginator("lookup_events").paginate(
                LookupAttributes=[{"AttributeKey": "EventName", "AttributeValue": "CreateStack"}],
                StartTime=time.time() - 3 * 3600) for e in page["Events"]]
            for e in events:
                detail = json.loads(e.get("CloudTrailEvent", "{}"))
                if detail.get("eventName") == "CreateStack" and \
                        (detail.get("responseElements") or {}).get("stackId") == stack_id:
                    principal = principal_arn(detail.get("userIdentity", {}))
                    break
            if principal:
                break
            time.sleep(20)
        if not principal:
            return "kubectl access: not given (the stack's CreateStack event isn't in CloudTrail yet)"
        eks = boto3.client("eks", region_name=region)
        cluster = props["ClusterName"]
        try:
            eks.create_access_entry(clusterName=cluster, principalArn=principal, type="STANDARD")
        except eks.exceptions.ResourceInUseException:
            pass  # it has one already
        eks.associate_access_policy(
            clusterName=cluster, principalArn=principal, accessScope={"type": "namespace", "namespaces": [NS]},
            policyArn=f"arn:{props.get('Partition', 'aws')}:eks::aws:cluster-access-policy/AmazonEKSViewPolicy")
        return f"kubectl access: {principal} may read namespace {NS} (aws eks update-kubeconfig --name {cluster})"
    except Exception as e:
        print(f"no kubectl access for the launcher: {e}")
        return f"kubectl access: not given ({type(e).__name__}: {str(e)[:160]})"


def principal_arn(identity):
    """The IAM principal an access entry can name for a CloudTrail userIdentity: the role behind an assumed-role
    session (with its path, as IAM has it), an IAM user, or the account root."""
    kind = identity.get("type")
    if kind == "AssumedRole":
        return (identity.get("sessionContext", {}).get("sessionIssuer") or {}).get("arn")
    if kind in ("IAMUser", "Root"):
        return identity.get("arn")
    return None


def cloudfront_ingress(props, action):
    """Lets CloudFront's VPC origin service (its security group, CloudFront-VPCOrigins-Service-SG, which it makes
    in this VPC with the first VPC origin) reach the ALB on port 80, and nothing else."""
    ec2 = boto3.client("ec2", region_name=props["Region"])
    groups = ec2.describe_security_groups(Filters=[
        {"Name": "vpc-id", "Values": [props["VpcId"]]},
        {"Name": "group-name", "Values": ["CloudFront-VPCOrigins-Service-SG"]}])["SecurityGroups"]
    if not groups:
        if action == "revoke":
            return
        raise RuntimeError("CloudFront's VPC origin security group isn't in the VPC")
    rule = [{"IpProtocol": "tcp", "FromPort": 80, "ToPort": 80, "UserIdGroupPairs": [
        {"GroupId": groups[0]["GroupId"], "Description": "CloudFront VPC origin"}]}]
    try:
        if action == "authorize":
            ec2.authorize_security_group_ingress(GroupId=props["AlbSecurityGroup"], IpPermissions=rule)
        else:
            ec2.revoke_security_group_ingress(GroupId=props["AlbSecurityGroup"], IpPermissions=rule)
    except ec2.exceptions.ClientError as e:
        if e.response["Error"]["Code"] not in ("InvalidPermission.Duplicate", "InvalidPermission.NotFound"):
            raise


def admin_op(url, key, op, deadline, fence=""):
    """POSTs one /admin op over the engine's public URL, retrying while the load balancer catches up. `fence`, with
    AllowedCidrs: the pass CloudFront's function lets through from outside the allowed networks."""
    data = json.dumps(op).encode()
    headers = {"authorization": f"Bearer {key}", "content-type": "application/json"}
    if fence:
        headers["x-ampup-memory-fence"] = fence
    while True:
        req = urllib.request.Request(f"{url}/admin", data=data, method="POST", headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                return r.status, json.loads(r.read() or b"{}")
        except urllib.error.HTTPError as e:
            raw = e.read()
            try:
                body = json.loads(raw)
            except ValueError:
                body = raw.decode(errors="replace")[:300]
            # A 403 from CloudFront's AllowedCidrs function while a new pass reaches its edges: wait it out.
            fenced = e.code == 403 and "AllowedCidrs" in json.dumps(body)
            if (e.code not in (502, 503, 504) and not fenced) or time.time() > deadline:
                return e.code, body
        except (urllib.error.URLError, TimeoutError) as e:
            if time.time() > deadline:
                raise RuntimeError(f"{url}/admin unreachable: {e}") from None
        time.sleep(10)


def diagnose(args):
    """What runs in the namespace, its recent events and each pod's last log lines. Reads only; no secret values."""
    kube = Kube(args["ClusterName"], args["Region"])
    tail = int(args.get("TailLines", 60))
    pods = kube.call("GET", f"/api/v1/namespaces/{NS}/pods")[1].get("items", [])
    out = {"pods": [], "events": [], "nodes": []}
    for p in pods:
        st = p.get("status", {})
        row = {"name": p["metadata"]["name"], "phase": st.get("phase"), "node": p["spec"].get("nodeName"),
               "containers": [{"name": c["name"], "ready": c.get("ready"), "restarts": c.get("restartCount"),
                               "state": c.get("state")} for c in st.get("containerStatuses", []) +
                              st.get("initContainerStatuses", [])], "logs": {}}
        for c in p["spec"].get("initContainers", []) + p["spec"]["containers"]:
            row["logs"][c["name"]] = kube.text(
                f"/api/v1/namespaces/{NS}/pods/{p['metadata']['name']}/log?container={c['name']}&tailLines={tail}")
        out["pods"].append(row)
    events = kube.call("GET", f"/api/v1/namespaces/{NS}/events")[1].get("items", [])
    out["events"] = [f"{e.get('lastTimestamp')} {e['involvedObject']['kind']}/{e['involvedObject']['name']} "
                     f"{e.get('reason')}: {e.get('message')}" for e in events[-40:]]
    for n in kube.call("GET", "/api/v1/nodes")[1].get("items", []):
        out["nodes"].append({"name": n["metadata"]["name"], "addresses": n["status"].get("addresses"),
                             "labels": {k: v for k, v in n["metadata"]["labels"].items()
                                        if k.startswith(("node.kubernetes.io/instance-type", "kubernetes.io/arch",
                                                         "topology.kubernetes.io/zone"))}})
    for kind, name in (("Ingress", "memstore"), ("Deployment", "memstore"), ("Deployment", "memstore-agent"),
                       ("Job", "memstore-enroll")):
        o = kube.get(kind, name)
        out[f"{kind}/{name}"] = o.get("status") if o else None
    return out
