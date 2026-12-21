"""
The cluster's zones (bootstrap.py `cluster_zones`): a new stack's skip zones EKS refuses, by zone ID; a stack that has
subnets keeps their zones, so an update never moves them. Standard library only: boto3 is stubbed, EC2 is a fake.
"""

import os
import sys
import types
import unittest

for m in ("boto3", "botocore", "botocore.signers", "botocore.session"):
    sys.modules.setdefault(m, types.ModuleType(m))
sys.modules["botocore.signers"].RequestSigner = object
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bootstrap"))
import bootstrap as b  # noqa: E402

NAMES = ["us-east-1a", "us-east-1b", "us-east-1c", "us-east-1d", "us-east-1e", "us-east-1f"]


class Ec2:
    def __init__(self, ids, subnets=()):
        self.ids, self.subnets = ids, list(subnets)

    def describe_subnets(self, Filters):
        return {"Subnets": [{"CidrBlock": c, "AvailabilityZone": z} for c, z in self.subnets]}

    def describe_availability_zones(self, Filters):
        return {"AvailabilityZones": [{"ZoneName": n, "ZoneId": i} for n, i in zip(NAMES, self.ids)]}


def pick(ids, subnets=(), request="Create", physical=""):
    b.boto3.client = lambda *a, **k: Ec2(ids, subnets)
    return b.cluster_zones(request, {"Region": "us-east-1", "VpcId": "vpc-1", "Zones": NAMES}, physical)


class ClusterZones(unittest.TestCase):
    def test_a_new_stack_takes_the_first_two_zones(self):
        self.assertEqual(pick(["use1-az1", "use1-az2", "use1-az4", "use1-az6", "use1-az3", "use1-az5"]),
                         {"A": "us-east-1a", "B": "us-east-1b"})

    def test_a_new_stack_skips_a_zone_eks_refuses(self):
        # An account whose us-east-1b is use1-az3.
        self.assertEqual(pick(["use1-az2", "use1-az3", "use1-az1", "use1-az4", "use1-az5", "use1-az6"]),
                         {"A": "us-east-1a", "B": "us-east-1c"})

    def test_a_stack_with_subnets_keeps_their_zones_even_in_a_refused_zone(self):
        z = pick(["use1-az2", "use1-az3", "use1-az1", "use1-az4", "use1-az5", "use1-az6"],
                 [("10.42.0.0/18", "us-east-1a"), ("10.42.64.0/18", "us-east-1b")], request="Update")
        self.assertEqual(z, {"A": "us-east-1a", "B": "us-east-1b"})

    def test_its_own_answer_never_changes(self):
        self.assertEqual(pick([], request="Update", physical="cluster-zones/us-east-1d,us-east-1f"),
                         {"A": "us-east-1d", "B": "us-east-1f"})

    def test_delete_does_nothing(self):
        self.assertEqual(pick([], request="Delete", physical="cluster-zones/us-east-1a,us-east-1b"), {})


if __name__ == "__main__":
    unittest.main()
