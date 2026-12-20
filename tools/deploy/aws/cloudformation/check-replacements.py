#!/usr/bin/env python3
"""Refuses a release that would replace what a running stack can't lose.

    check-replacements.py <change-set.json>

<change-set.json> is `aws cloudformation describe-change-set` for a change set from a stack launched on the
published template to the template about to be published (publish.sh makes it when CHECK_STACK names one).
An update that replaces the VPC, a subnet, the cluster, the memory's bucket, its Glue database or a secret
loses the stack's network, its engine or its memory: exit 1, naming each. A replacement AWS can't decide
until the update runs ("Conditional") is printed, not refused.
"""
import json
import sys

# What a stack keeps for as long as it runs: replacing any of these moves the cluster or drops the memory.
KEPT = {
    "AWS::EC2::VPC",
    "AWS::EC2::Subnet",
    "AWS::EKS::Cluster",
    "AWS::S3::Bucket",
    "AWS::Glue::Database",
    "AWS::SecretsManager::Secret",
    "AWS::CloudFront::Distribution",
}


def problems(change_set: dict) -> tuple[list[str], list[str]]:
    refused, maybe = [], []
    for c in change_set.get("Changes", []):
        r = c.get("ResourceChange", {})
        if r.get("ResourceType") not in KEPT or r.get("Action") not in ("Modify", "Remove"):
            continue
        what = f"{r.get('LogicalResourceId')} ({r.get('ResourceType')})"
        if r.get("Action") == "Remove":
            refused.append(f"{what} would be deleted")
        elif r.get("Replacement") == "True":
            refused.append(f"{what} would be replaced")
        elif r.get("Replacement") == "Conditional":
            maybe.append(f"{what} may be replaced")
    return refused, maybe


def main() -> int:
    refused, maybe = problems(json.load(open(sys.argv[1])))
    for m in maybe:
        print(f"check: {m}", file=sys.stderr)
    for p in refused:
        print(f"refused: {p}", file=sys.stderr)
    return 1 if refused else 0


if __name__ == "__main__":
    sys.exit(main())
