#!/usr/bin/env python3
"""Fails when memstore.yaml creates a resource type launch-policy.json doesn't cover.

Every resource type the template uses is mapped to the policy statement that lets the person launching the stack
create it. A new type in the template fails this check until the policy (and this map) are updated, so the policy
can't fall behind what the stack makes. Run: python3 tools/deploy/aws/cloudformation/check-launch-policy.py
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
}
# Custom resources run in the bootstrap function, as its own role: the launcher only invokes it.
CUSTOM = ("BootstrapFunctionThroughCloudFormation", "lambda:*Function")


def main() -> int:
    template = (HERE / "memstore.yaml").read_text()
    policy = json.loads((HERE / "launch-policy.json").read_text())
    statements = {s["Sid"]: s for s in policy["Statement"]}
    types = sorted(set(re.findall(r"(?m)^    Type: ((?:AWS|Custom)::[A-Za-z0-9:]+)", template)))
    problems = []
    # A list item with nothing after its dash is null, which CloudFormation refuses only at CreateStack (cfn-lint
    # passes it): an empty value is "".
    for n, line in enumerate(template.splitlines(), 1):
        if re.fullmatch(r"\s*-\s*(#.*)?", line):
            problems.append(f"memstore.yaml line {n}: a list item with no value is null; write \"\" for an empty one")
    for t in types:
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
        print(f"launch-policy.json covers all {len(types)} resource types in memstore.yaml")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
