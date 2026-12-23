"""
A stack in the buyer's own VPC (bootstrap.py `preflight`): a VPC that is ready passes and says which subnets the
cluster, the ALB and the gateway endpoint go in; each thing that isn't is named, all at once, before anything is made;
a cluster can't move to another VPC or other subnets; the reach test runs inside the subnets and always detaches.
Standard library only: boto3 and botocore are stubbed, and EC2, EKS and Lambda are fakes.
"""

import io
import json
import os
import sys
import types
import unittest

for m in ("boto3", "botocore", "botocore.signers", "botocore.session"):
    sys.modules.setdefault(m, types.ModuleType(m))
sys.modules["botocore.signers"].RequestSigner = object
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bootstrap"))
import bootstrap as b  # noqa: E402

VPC = "vpc-0123456789abcdef0"


class AwsError(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.response = {"Error": {"Code": code}}


def subnet(sid, zone, zone_id, free=250, vpc=VPC):
    return {"SubnetId": sid, "VpcId": vpc, "AvailabilityZone": zone, "AvailabilityZoneId": zone_id,
            "AvailableIpAddressCount": free}


OPEN_ACL = [{"Egress": True, "RuleNumber": 100, "Protocol": "-1", "CidrBlock": "0.0.0.0/0", "RuleAction": "allow"},
            {"Egress": False, "RuleNumber": 100, "Protocol": "-1", "CidrBlock": "0.0.0.0/0", "RuleAction": "allow"},
            {"Egress": True, "RuleNumber": 32767, "Protocol": "-1", "CidrBlock": "0.0.0.0/0", "RuleAction": "deny"},
            {"Egress": False, "RuleNumber": 32767, "Protocol": "-1", "CidrBlock": "0.0.0.0/0", "RuleAction": "deny"}]


class Pages:
    def __init__(self, key, items):
        self.key, self.items = key, items

    def paginate(self, **_):
        return [{self.key: self.items}]


class Ec2:
    def __init__(self):
        self.dns = {"enableDnsSupport": True, "enableDnsHostnames": True}
        self.igw = True
        self.subnets = [subnet("subnet-aaaaaaaa", "us-east-1a", "use1-az6"),
                        subnet("subnet-bbbbbbbb", "us-east-1b", "use1-az1"),
                        subnet("subnet-cccccccc", "us-east-1c", "use1-az2")]
        self.main_route = {"DestinationCidrBlock": "0.0.0.0/0", "NatGatewayId": "nat-1", "State": "active"}
        self.own_tables = []  # explicit associations
        self.acl = OPEN_ACL
        self.service_zones = ["us-east-1b", "us-east-1c"]
        self.interfaces = []  # the reach test's, still being deleted

    def describe_vpcs(self, VpcIds):
        if VpcIds != [VPC]:
            raise AwsError("InvalidVpcID.NotFound")
        return {"Vpcs": [{"VpcId": VPC}]}

    def describe_vpc_attribute(self, VpcId, Attribute):
        return {Attribute[0].upper() + Attribute[1:]: {"Value": self.dns[Attribute]}}

    def describe_internet_gateways(self, Filters):
        return {"InternetGateways": [{"InternetGatewayId": "igw-1"}] if self.igw else []}

    def describe_subnets(self, SubnetIds):
        known = {s["SubnetId"]: s for s in self.subnets}
        if any(s not in known for s in SubnetIds):
            raise AwsError("InvalidSubnetID.NotFound")
        return {"Subnets": [known[s] for s in SubnetIds]}

    def describe_vpc_endpoint_services(self, ServiceNames):
        return {"ServiceDetails": [{"AvailabilityZones": self.service_zones}]}

    def describe_network_interfaces(self, Filters):
        return {"NetworkInterfaces": self.interfaces}

    def get_paginator(self, op):
        if op == "describe_route_tables":
            main = {"RouteTableId": "rtb-main", "Associations": [{"Main": True}], "Routes": [self.main_route]}
            return Pages("RouteTables", [main] + self.own_tables)
        acl = {"NetworkAclId": "acl-1", "Entries": self.acl,
               "Associations": [{"SubnetId": s["SubnetId"]} for s in self.subnets]}
        return Pages("NetworkAcls", [acl])


class Eks:
    def __init__(self, cluster=None):
        self.cluster = cluster

    def describe_cluster(self, name):
        if not self.cluster:
            raise AwsError("ResourceNotFoundException")
        return {"cluster": {"resourcesVpcConfig": self.cluster}}


class Lambda:
    def __init__(self, failed=(), role_not_ready=0):
        self.failed, self.configs, self.invoked, self.invoked_in = list(failed), [], None, []
        self.role_not_ready = role_not_ready
        self.vpc = {"SubnetIds": [], "SecurityGroupIds": []}

    def get_function_configuration(self, FunctionName):
        return {"State": "Active", "LastUpdateStatus": "Successful", "VpcConfig": self.vpc}

    def update_function_configuration(self, FunctionName, VpcConfig):
        if self.role_not_ready:
            self.role_not_ready -= 1
            raise AwsError("InvalidParameterValueException")
        self.configs.append(VpcConfig)
        self.vpc = VpcConfig

    def invoke(self, FunctionName, Payload):
        self.invoked = json.loads(Payload)
        self.invoked_in.append(self.vpc["SubnetIds"])
        return {"Payload": io.BytesIO(json.dumps({"failed": self.failed}).encode())}


def props(**over):
    p = {"Region": "us-east-1", "ClusterName": "ampup-memory-x", "VpcId": VPC,
         "SubnetIds": "subnet-aaaaaaaa,subnet-bbbbbbbb", "AlbSubnetIds": "", "EndpointSubnetIds": "",
         "EndpointService": "", "ReachFunction": "fn", "ReachSecurityGroup": "sg-1",
         "EngineImage": "123456789012.dkr.ecr.us-east-1.amazonaws.com/ampup/engine@sha256:" + "0" * 64,
         "KubectlImage": "registry.k8s.io/kubectl:v1.33.4", "ControlPlaneUrl": "https://cp.example.com",
         "Enroll": "true", "ModelProvider": "bedrock", "ModelGatewayUrl": "", "Auth0Issuer": "https://auth.example/"}
    p.update(over)
    return p


class Preflight(unittest.TestCase):
    def run_preflight(self, p=None, ec2=None, eks=None, lam=None):
        self.ec2, self.eks, self.lam = ec2 or Ec2(), eks or Eks(), lam or Lambda()
        clients = {"ec2": self.ec2, "eks": self.eks, "lambda": self.lam}
        before = getattr(sys.modules["boto3"], "client", None)
        sys.modules["boto3"].client = lambda name, **_: clients[name]
        self.addCleanup(setattr, sys.modules["boto3"], "client", before)
        return b.preflight("Create", p or props(), deadline=float("inf"))

    def problems(self, **kw):
        with self.assertRaises(ValueError) as e:
            self.run_preflight(**kw)
        return str(e.exception)

    def test_a_ready_vpc_passes_and_says_where_each_part_goes(self):
        out = self.run_preflight()
        self.assertEqual(out, {"SubnetIds": "subnet-aaaaaaaa,subnet-bbbbbbbb",
                               "AlbSubnetIds": "subnet-aaaaaaaa,subnet-bbbbbbbb", "EndpointSubnetIds": ""})

    def test_the_reach_test_runs_inside_each_subnet_then_detaches(self):
        self.run_preflight()
        self.assertEqual(self.lam.invoked_in, [["subnet-aaaaaaaa"], ["subnet-bbbbbbbb"]])
        self.assertEqual(self.lam.configs[-1], {"SubnetIds": [], "SecurityGroupIds": []})
        hosts = {t[0] for t in self.lam.invoked["targets"]}
        for h in ("api.ecr.us-east-1.amazonaws.com", "123456789012.dkr.ecr.us-east-1.amazonaws.com",
                  "eks-auth.us-east-1.api.aws", "cp.example.com", "auth.example", "registry.k8s.io",
                  "glue.us-east-1.amazonaws.com", "s3.us-east-1.amazonaws.com",
                  "ampup-memory-preflight.s3.us-east-1.amazonaws.com",
                  "bedrock-runtime.us-east-1.amazonaws.com"):
            self.assertIn(h, hosts)

    def test_three_subnets_are_each_tested_and_the_answer_never_waits_for_the_interfaces(self):
        ec2 = Ec2()
        ec2.interfaces = [{"NetworkInterfaceId": "eni-1"}]  # Lambda hasn't deleted them yet: a wait would never end
        three = "subnet-aaaaaaaa,subnet-bbbbbbbb,subnet-cccccccc"
        out = self.run_preflight(p=props(SubnetIds=three), ec2=ec2)
        self.assertEqual(out["SubnetIds"], three)
        self.assertEqual(self.lam.invoked_in, [["subnet-aaaaaaaa"], ["subnet-bbbbbbbb"], ["subnet-cccccccc"]])
        self.assertEqual(self.lam.configs[-1], {"SubnetIds": [], "SecurityGroupIds": []})

    def test_more_subnets_than_the_reach_test_has_time_for_are_refused_before_it_runs(self):
        ec2 = Ec2()
        ec2.subnets.append(subnet("subnet-dddddddd", "us-east-1d", "use1-az4"))
        four = "subnet-aaaaaaaa,subnet-bbbbbbbb,subnet-cccccccc,subnet-dddddddd"
        lam = Lambda()
        msg = self.problems(p=props(SubnetIds=four), ec2=ec2, lam=lam)
        self.assertIn("SubnetIds has 4 subnets; give two or 3", msg)
        self.assertEqual(lam.configs, [])

    def test_a_subnet_there_is_no_time_left_to_join_fails_by_name_and_the_function_detaches(self):
        clock = [1000.0]
        lam = Lambda()
        update = lam.update_function_configuration

        def slow_update(FunctionName, VpcConfig):
            clock[0] += 230 if VpcConfig["SubnetIds"] else 5  # joining a subnet takes minutes; detaching doesn't
            update(FunctionName, VpcConfig)

        lam.update_function_configuration = slow_update
        client = getattr(sys.modules["boto3"], "client", None)
        sys.modules["boto3"].client = lambda name, **_: lam
        self.addCleanup(setattr, sys.modules["boto3"], "client", client)
        b.time.time, before = (lambda: clock[0]), b.time.time
        self.addCleanup(setattr, b.time, "time", before)
        with self.assertRaises(TimeoutError) as e:
            b.reach_test(props(), ["subnet-aaaaaaaa", "subnet-bbbbbbbb", "subnet-cccccccc"], deadline=1000.0 + 600)
        self.assertIn("ran out of time after 2 of 3 subnets", str(e.exception))
        self.assertEqual(lam.invoked_in, [["subnet-aaaaaaaa"], ["subnet-bbbbbbbb"]])
        self.assertEqual(lam.configs[-1], {"SubnetIds": [], "SecurityGroupIds": []})
        self.assertLessEqual(clock[0], 1000.0 + 600)  # done by the deadline, so the stack is answered

    def test_an_image_in_another_region_s_ecr_adds_that_region_s_ecr_hosts(self):
        image = "123456789012.dkr.ecr.us-east-1.amazonaws.com/ampup/engine@sha256:" + "0" * 64
        hosts = [t[0] for t in b.reach_targets(props(Region="us-east-2", EngineImage=image))]
        for h in ("api.ecr.us-east-2.amazonaws.com", "api.ecr.us-east-1.amazonaws.com",
                  "123456789012.dkr.ecr.us-east-1.amazonaws.com",
                  "prod-us-east-2-starport-layer-bucket.s3.us-east-2.amazonaws.com",
                  "prod-us-east-1-starport-layer-bucket.s3.us-east-1.amazonaws.com"):
            self.assertIn(h, hosts)
        same = [t[0] for t in b.reach_targets(props())]
        self.assertEqual(len(same), len(set(same)))  # in the stack's own region nothing is asked twice
        self.assertEqual(sum("starport" in h for h in same), 1)

    def test_an_unreachable_host_is_named_and_the_function_still_detaches(self):
        lam = Lambda(failed=[{"host": "cp.example.com", "port": 443, "why": "the AmpUp control plane",
                              "error": "timeout"}])
        msg = self.problems(lam=lam)
        self.assertIn("cp.example.com:443 from subnet-aaaaaaaa (the AmpUp control plane: timeout)", msg)
        self.assertEqual(lam.configs[-1], {"SubnetIds": [], "SecurityGroupIds": []})

    def test_every_problem_is_listed_at_once_and_no_reach_test_runs(self):
        ec2 = Ec2()
        ec2.dns["enableDnsHostnames"] = False
        ec2.igw = False
        ec2.subnets[0]["AvailabilityZoneId"] = "use1-az3"
        ec2.subnets[1]["AvailableIpAddressCount"] = 20
        msg = self.problems(ec2=ec2)
        self.assertEqual(self.lam.configs, [])
        for part in ("DNS hostnames", "no internet gateway", "use1-az3", "a zone EKS refuses",
                     "subnet-bbbbbbbb has 20 free addresses"):
            self.assertIn(part, msg)

    def test_subnets_in_one_zone_are_refused(self):
        msg = self.problems(p=props(SubnetIds="subnet-aaaaaaaa"))
        self.assertIn("SubnetIds must be in two or more zones", msg)

    def test_a_subnet_of_another_vpc_or_none_at_all_is_refused(self):
        ec2 = Ec2()
        ec2.subnets.append(subnet("subnet-dddddddd", "us-east-1d", "use1-az4", vpc="vpc-other0000"))
        self.assertIn("subnet-dddddddd is in vpc-other0000", self.problems(
            ec2=ec2, p=props(SubnetIds="subnet-aaaaaaaa,subnet-dddddddd")))
        self.assertIn("isn't in us-east-1", self.problems(p=props(SubnetIds="subnet-aaaaaaaa,subnet-99999999")))

    def test_a_public_subnet_a_blackhole_or_no_route_is_refused(self):
        for route, said in (({"DestinationCidrBlock": "0.0.0.0/0", "GatewayId": "igw-1"}, "is a public subnet"),
                            ({"DestinationCidrBlock": "0.0.0.0/0", "NatGatewayId": "nat-1", "State": "blackhole"},
                             "blackhole"),
                            ({"DestinationCidrBlock": "10.0.0.0/16", "GatewayId": "local"}, "no default route")):
            ec2 = Ec2()
            ec2.main_route = route
            self.assertIn(said, self.problems(ec2=ec2))

    def test_a_route_over_vpn_direct_connect_or_a_firewall_is_the_buyers_own_path(self):
        for route in ({"GatewayId": "vgw-1"}, {"GatewayId": "vpce-1"}, {"TransitGatewayId": "tgw-1"},
                      {"NetworkInterfaceId": "eni-1"}):
            ec2 = Ec2()
            ec2.main_route = dict(route, DestinationCidrBlock="0.0.0.0/0", State="active")
            self.run_preflight(ec2=ec2)

    def test_a_subnets_own_route_table_wins_over_the_main_one(self):
        ec2 = Ec2()
        ec2.main_route = {"DestinationCidrBlock": "0.0.0.0/0", "GatewayId": "igw-1"}
        ec2.own_tables = [{"RouteTableId": "rtb-1", "Associations": [{"SubnetId": s} for s in
                                                                     ("subnet-aaaaaaaa", "subnet-bbbbbbbb")],
                           "Routes": [{"DestinationCidrBlock": "0.0.0.0/0", "TransitGatewayId": "tgw-1"}]}]
        self.run_preflight(ec2=ec2)

    def test_a_network_acl_that_blocks_https_or_its_answers_is_refused(self):
        ec2 = Ec2()
        ec2.acl = [{"Egress": True, "RuleNumber": 10, "Protocol": "6", "PortRange": {"From": 443, "To": 443},
                    "CidrBlock": "0.0.0.0/0", "RuleAction": "deny"}] + OPEN_ACL
        self.assertIn("doesn't let HTTPS (TCP 443) out", self.problems(ec2=ec2))
        ec2 = Ec2()
        ec2.acl = [{"Egress": False, "RuleNumber": 10, "Protocol": "-1", "CidrBlock": "0.0.0.0/0",
                    "RuleAction": "deny"}] + OPEN_ACL
        self.assertIn("doesn't let answers back in", self.problems(ec2=ec2))

    def test_an_acl_rule_for_the_vpc_only_does_not_count_for_the_internet(self):
        acl = {"Entries": [{"Egress": True, "RuleNumber": 1, "Protocol": "-1", "CidrBlock": "10.0.0.0/8",
                            "RuleAction": "allow"}]}
        self.assertFalse(b.acl_allows(acl, True, 443, b.SOME_INTERNET_HOST))

    def test_alb_subnets_in_a_zone_cloudfront_refuses_or_whose_acl_blocks_its_answers_are_refused(self):
        ec2 = Ec2()
        ec2.subnets.append(subnet("subnet-eeeeeeee", "us-east-1e", "use1-az3"))
        self.assertIn("a zone CloudFront's VPC origins can't use",
                      self.problems(ec2=ec2, p=props(AlbSubnetIds="subnet-cccccccc,subnet-eeeeeeee")))
        ec2 = Ec2()
        ec2.acl = [{"Egress": True, "RuleNumber": 10, "Protocol": "6", "PortRange": {"From": 1024, "To": 65535},
                    "CidrBlock": "0.0.0.0/0", "RuleAction": "deny"}] + OPEN_ACL
        self.assertIn("doesn't let the load balancer answer CloudFront", self.problems(ec2=ec2))

    def test_the_gateway_endpoint_takes_one_subnet_in_each_zone_its_service_covers(self):
        p = props(SubnetIds="subnet-aaaaaaaa,subnet-bbbbbbbb,subnet-cccccccc",
                  EndpointService="com.amazonaws.vpce.us-east-1.vpce-svc-0123", ModelProvider="gateway",
                  ModelGatewayUrl="https://litellm.internal/v1")
        out = self.run_preflight(p=p)
        self.assertEqual(out["EndpointSubnetIds"], "subnet-bbbbbbbb,subnet-cccccccc")
        hosts = {t[0] for t in self.lam.invoked["targets"]}
        self.assertNotIn("litellm.internal", hosts)  # reached through the endpoint, not tried from the subnets
        ec2 = Ec2()
        ec2.service_zones = ["us-east-1c"]
        self.assertIn("must be in two of those", self.problems(ec2=ec2, p=p))

    def test_a_gateway_on_the_internet_is_tried_on_its_own_port(self):
        self.run_preflight(p=props(ModelProvider="gateway", ModelGatewayUrl="http://gw.example:4000/v1"))
        self.assertIn(["gw.example", 4000, "your model gateway"], self.lam.invoked["targets"])

    def test_alb_subnets_default_to_the_clusters_and_can_be_given(self):
        out = self.run_preflight(p=props(AlbSubnetIds="subnet-bbbbbbbb,subnet-cccccccc"))
        self.assertEqual(out["AlbSubnetIds"], "subnet-bbbbbbbb,subnet-cccccccc")
        self.assertIn("AlbSubnetIds must be in two or more zones",
                      self.problems(p=props(AlbSubnetIds="subnet-cccccccc")))

    def test_a_cluster_can_not_move_to_another_vpc_or_other_subnets(self):
        same = Eks({"vpcId": VPC, "subnetIds": ["subnet-bbbbbbbb", "subnet-aaaaaaaa"]})
        self.run_preflight(eks=same, p=props(SubnetIds="subnet-aaaaaaaa,subnet-bbbbbbbb,subnet-aaaaaaaa"))
        moved = Eks({"vpcId": "vpc-elsewhere0", "subnetIds": ["subnet-x"]})
        self.assertIn("its VPC can't change", self.problems(eks=moved))
        other = Eks({"vpcId": VPC, "subnetIds": ["subnet-aaaaaaaa", "subnet-cccccccc"]})
        self.assertIn("SubnetIds can't change", self.problems(eks=other))

    def test_an_update_after_install_skips_free_addresses_and_the_reach_test(self):
        ec2 = Ec2()
        ec2.subnets[0]["AvailableIpAddressCount"] = 20  # its own nodes use them now
        lam = Lambda(failed=[{"host": "registry.k8s.io", "port": 443, "why": "x", "error": "timeout"}])
        self.run_preflight(ec2=ec2, lam=lam, eks=Eks({"vpcId": VPC, "subnetIds": ["subnet-aaaaaaaa",
                                                                                 "subnet-bbbbbbbb"]}))
        self.assertEqual(lam.configs, [])

    def test_a_role_lambda_can_not_use_yet_is_retried(self):
        b.time.sleep, before = (lambda s: None), b.time.sleep
        self.addCleanup(setattr, b.time, "sleep", before)
        self.run_preflight(lam=Lambda(role_not_ready=2))
        self.assertEqual(self.lam.invoked_in, [["subnet-aaaaaaaa"], ["subnet-bbbbbbbb"]])

    def test_delete_detaches_a_left_attached_reach_test_and_waits_for_its_interfaces(self):
        lam = Lambda()
        lam.vpc = {"SubnetIds": ["subnet-aaaaaaaa"], "SecurityGroupIds": ["sg-1"]}
        ec2 = Ec2()
        gone = iter([[{"NetworkInterfaceId": "eni-1"}], []])
        ec2.describe_network_interfaces = lambda Filters: {"NetworkInterfaces": next(gone)}
        b.time.sleep, before = (lambda s: None), b.time.sleep
        self.addCleanup(setattr, b.time, "sleep", before)
        clients = {"ec2": ec2, "lambda": lam}
        sys.modules["boto3"].client = lambda name, **_: clients[name]
        self.assertEqual(b.preflight("Delete", props(), float("inf")), {})
        self.assertEqual(lam.vpc, {"SubnetIds": [], "SecurityGroupIds": []})


class Reach(unittest.TestCase):
    def test_reach_says_which_hosts_failed(self):
        out = b.reach({"targets": [["127.0.0.1", 9, "nothing listens"]]}, None)
        self.assertEqual([f["host"] for f in out["failed"]], ["127.0.0.1"])


if __name__ == "__main__":
    unittest.main()
