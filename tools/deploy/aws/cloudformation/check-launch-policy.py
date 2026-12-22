#!/usr/bin/env python3
"""Fails when memstore.yaml creates a resource type launch-policy.json doesn't cover.

Every resource type the template uses is mapped to the policy statement that lets the person launching the stack
create it. A new type in the template fails this check until the policy (and this map) are updated, so the policy
can't fall behind what the stack makes. Run: python3 tools/deploy/aws/cloudformation/check-launch-policy.py

launch-policy-own-vpc.json is for a stack in the buyer's own VPC (VpcId): launch-policy.json less every action that
makes or changes a VPC, subnet, route table, route or gateway. It must be exactly that (`--write` makes it so), so
the two can't drift apart and the own-VPC one can never make network.
"""
import json
import pathlib
import re
import sys

HERE = pathlib.Path(__file__).parent

# Resource type -> the policy statement (Sid) that covers it, and an action that statement must allow.
COVERED = {
    "AWS::EC2::VPC": ("NetworkSecretAndHttpsThroughCloudFormation", "ec2:*Vpc"),
    "AWS::EC2::InternetGateway": ("NetworkSecretAndHttpsThroughCloudFormation", "ec2:*InternetGateway"),
    "AWS::EC2::VPCGatewayAttachment": ("NetworkSecretAndHttpsThroughCloudFormation", "ec2:*InternetGateway"),
    "AWS::EC2::RouteTable": ("NetworkSecretAndHttpsThroughCloudFormation", "ec2:*RouteTable*"),
    "AWS::EC2::Route": ("NetworkSecretAndHttpsThroughCloudFormation", "ec2:*Route"),
    "AWS::EC2::Subnet": ("NetworkSecretAndHttpsThroughCloudFormation", "ec2:*Subnet"),
    "AWS::EC2::SubnetRouteTableAssociation": ("NetworkSecretAndHttpsThroughCloudFormation", "ec2:*RouteTable*"),
    "AWS::EC2::SecurityGroup": ("NetworkSecretAndHttpsThroughCloudFormation", "ec2:*SecurityGroup"),
    "AWS::EC2::VPCEndpoint": ("NetworkSecretAndHttpsThroughCloudFormation", "ec2:CreateVpcEndpoint"),
    "AWS::IAM::Role": ("StackRolesOnly", "iam:CreateRole"),
    "AWS::EKS::Cluster": ("ClusterThroughCloudFormation", "eks:CreateCluster"),
    "AWS::EKS::AccessEntry": ("ClusterThroughCloudFormation", "eks:*AccessEntry"),
    "AWS::EKS::PodIdentityAssociation": ("ClusterThroughCloudFormation", "eks:*PodIdentityAssociation"),
    "AWS::S3::Bucket": ("MemoryBucketThroughCloudFormation", "s3:CreateBucket"),
    "AWS::S3::BucketPolicy": ("MemoryBucketThroughCloudFormation", "s3:PutBucket*"),
    "AWS::SecretsManager::Secret": ("NetworkSecretAndHttpsThroughCloudFormation", "secretsmanager:*Secret"),
    "AWS::Lambda::Function": ("BootstrapFunctionThroughCloudFormation", "lambda:*Function"),
    "AWS::CloudFront::VpcOrigin": ("NetworkSecretAndHttpsThroughCloudFormation", "cloudfront:*VpcOrigin"),
    "AWS::CloudFront::Distribution": ("NetworkSecretAndHttpsThroughCloudFormation", "cloudfront:*Distribution"),
    "AWS::CloudFront::Function": ("NetworkSecretAndHttpsThroughCloudFormation", "cloudfront:*Function"),
    # CloudFormation's own placeholder (NetworkReady): no AWS call, so no permission.
    "AWS::CloudFormation::WaitConditionHandle": None,
}
# The network a stack in the buyer's own VPC never makes: launch-policy-own-vpc.json leaves these out.
NETWORK = "NetworkSecretAndHttpsThroughCloudFormation"
MAKES_NETWORK = ["ec2:*Vpc", "ec2:*VpcAttribute", "ec2:*InternetGateway", "ec2:*RouteTable*", "ec2:*Route",
                 "ec2:*Subnet", "ec2:ModifySubnetAttribute"]
OWN_VPC_TYPES = {"AWS::EC2::VPC", "AWS::EC2::InternetGateway", "AWS::EC2::VPCGatewayAttachment",
                 "AWS::EC2::RouteTable", "AWS::EC2::Route", "AWS::EC2::Subnet", "AWS::EC2::SubnetRouteTableAssociation"}
# Custom resources run in the bootstrap function, as its own role: the launcher only invokes it.
CUSTOM = ("BootstrapFunctionThroughCloudFormation", "lambda:*Function")


def own_vpc_policy(policy: dict) -> dict:
    """launch-policy.json less the actions that make network."""
    own = json.loads(json.dumps(policy))
    for s in own["Statement"]:
        if s["Sid"] == NETWORK:
            s["Action"] = [a for a in s["Action"] if a not in MAKES_NETWORK]
    return own


def main() -> int:
    template = (HERE / "memstore.yaml").read_text()
    policy = json.loads((HERE / "launch-policy.json").read_text())
    own_path = HERE / "launch-policy-own-vpc.json"
    if "--write" in sys.argv:
        own_path.write_text(json.dumps(own_vpc_policy(policy), indent=2) + "\n")
    problems = []
    if not own_path.exists() or json.loads(own_path.read_text()) != own_vpc_policy(policy):
        problems.append("launch-policy-own-vpc.json isn't launch-policy.json less the network actions "
                        "(run check-launch-policy.py --write)")
    missing = [a for a in MAKES_NETWORK if a not in {x for s in policy["Statement"] if s["Sid"] == NETWORK
                                                     for x in s["Action"]}]
    for a in missing:
        problems.append(f"{a}: the own-VPC policy leaves it out, but launch-policy.json's {NETWORK} has no such action")
    # The own-VPC policy covers every type a stack in your own VPC makes; the network types are the stack's own VPC's.
    for t, need in COVERED.items():
        if need and need[0] == NETWORK and need[1] in MAKES_NETWORK and t not in OWN_VPC_TYPES:
            problems.append(f"{t}: a stack in your own VPC makes it, but the own-VPC policy has no {need[1]}")
    # ...and the template must make each of them only for a VPC of its own (a NewVpc condition), or the own-VPC
    # policy would fall short at launch.
    for name, typ, cond in re.findall(r"(?m)^  ([A-Za-z0-9]+):\n    Type: ([A-Za-z0-9:]+)\n(?:    Condition: (\w+)\n)?",
                                      template):
        if typ in OWN_VPC_TYPES and not (cond or "").startswith("NewVpc"):
            problems.append(f"{name} ({typ}): made in your own VPC too (no NewVpc condition), but the own-VPC "
                            "policy can't make it")
    statements = {s["Sid"]: s for s in policy["Statement"]}
    types = sorted(set(re.findall(r"(?m)^    Type: ((?:AWS|Custom)::[A-Za-z0-9:]+)", template)))
    # A list item with nothing after its dash is null, which CloudFormation refuses only at CreateStack (cfn-lint
    # passes it): an empty value is "".
    for n, line in enumerate(template.splitlines(), 1):
        if re.fullmatch(r"\s*-\s*(#.*)?", line):
            problems.append(f"memstore.yaml line {n}: a list item with no value is null; write \"\" for an empty one")
    for t in types:
        if COVERED.get(t, ()) is None:
            continue
        need = CUSTOM if t.startswith("Custom::") else COVERED.get(t)
        if not need:
            problems.append(f"{t}: not in launch-policy.json (add its create, read and delete actions, then map it here)")
            continue
        sid, action = need
        actions = statements.get(sid, {}).get("Action", [])
        actions = [actions] if isinstance(actions, str) else actions
        if action not in actions:
            problems.append(f"{t}: statement {sid} doesn't allow {action}")
    managed = set(re.findall(r"arn:\$\{AWS::Partition\}:iam::aws:policy/([A-Za-z0-9/_-]+)", template))
    allowed = {
        a.split(":policy/", 1)[1]
        for a in statements["OnlyTheManagedPoliciesTheTemplateNames"]["Condition"]["ArnEquals"]["iam:PolicyARN"]
    }
    for m in sorted(managed - allowed):
        problems.append(f"managed policy {m}: the template attaches it, the launch policy doesn't allow attaching it")
    for m in sorted(allowed - managed):
        problems.append(f"managed policy {m}: the launch policy allows attaching it, the template never does")
    # The template's URL may vary only in its key: a wildcard in the host would admit a bucket anyone can create
    # (`<our bucket>evil`), whose template could make any role it likes as `ampup-memory-*`.
    urls = statements["LaunchOnlyAmpUpTemplate"]["Condition"]["StringLike"]["cloudformation:TemplateUrl"]
    for u in [urls] if isinstance(urls, str) else urls:
        m = re.fullmatch(r"https://([a-z0-9.-]+)\.s3\.([a-z0-9-]+)\.amazonaws\.com/[^*]+/\*", u)
        if not m or "*" in m.group(1):
            problems.append(f"template URL {u}: name an exact bucket and region, with a wildcard only at the end of the key")
    # Everything that creates or changes a resource works only when CloudFormation makes the call. The exceptions:
    # the stack itself, reads, and service-linked roles (AWS makes those for the service, once per account).
    not_via_cfn = {
        "LaunchOnlyAmpUpTemplate",
        "ReadAmpUpTemplateAndCode",
        "ManageOwnStack",
        "ConsoleReads",
        "ServiceLinkedRolesEksAndCloudFrontNeed",
    }
    # Lambda fetches the bootstrap's zip with the launcher's own credentials, and a launcher in another account
    # reads our bucket only when its own policy allows it too (the bucket policy alone admits only our account):
    # every template bucket's code is readable, and nothing else is.
    buckets = sorted(re.match(r"https://([a-z0-9.-]+)\.s3\.", u).group(1) for u in ([urls] if isinstance(urls, str) else urls))
    reads = statements.get("ReadAmpUpTemplateAndCode", {})
    want = sorted(f"arn:aws:s3:::{b}/memstore/*" for b in buckets)
    got = reads.get("Resource")
    if reads.get("Action") != "s3:GetObject" or sorted([got] if isinstance(got, str) else got or []) != want:
        problems.append(f"statement ReadAmpUpTemplateAndCode: must allow s3:GetObject on {', '.join(want)} and nothing else")
    for sid, st in statements.items():
        if sid in not_via_cfn or st.get("Effect") != "Allow":
            continue
        via = st.get("Condition", {}).get("ForAnyValue:StringEquals", {}).get("aws:CalledVia")
        if via != "cloudformation.amazonaws.com":
            problems.append(f"statement {sid}: allows changes without aws:CalledVia cloudformation.amazonaws.com")
    # ConsoleReads holds only reads: what the quick-create page lists (SNS topics, IAM roles) and what kubectl
    # access needs (eks:DescribeCluster for `aws eks update-kubeconfig`), for any resource, so nothing in it may write.
    for a in statements.get("ConsoleReads", {}).get("Action", []):
        verb = a.split(":", 1)[1]
        if not verb.startswith(("Describe", "List", "Get", "Validate")):
            problems.append(f"statement ConsoleReads: {a} is not a read")
    # AWS's limit for a customer managed policy (whitespace not counted): the policy must fit in one.
    size = len(re.sub(r"\s", "", json.dumps(policy, separators=(",", ":"))))
    if size > 6144:
        problems.append(f"launch-policy.json is {size} characters: a managed policy holds 6144 at most")
    for p in problems:
        print(p, file=sys.stderr)
    if not problems:
        print(f"launch-policy.json covers all {len(types)} resource types in memstore.yaml; "
              "launch-policy-own-vpc.json is it less the network actions")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
