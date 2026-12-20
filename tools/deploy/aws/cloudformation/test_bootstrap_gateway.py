"""
A model gateway with its own CA (bootstrap.py `gateway_ca`): the engine trusts that CA beside the public ones, whatever
CloudFormation's form did to the PEM's lines, and a stack without one keeps its system roots. The stack's zones
(`zones`): ones EKS supports and a PrivateLink gateway's endpoint service is in, fixed once the subnets exist.
Standard library only: boto3 and botocore are stubbed, and Kubernetes and EC2 are fakes.
"""

import os
import ssl
import sys
import tempfile
import types
import unittest

for m in ("boto3", "botocore", "botocore.signers", "botocore.session"):
    sys.modules.setdefault(m, types.ModuleType(m))
sys.modules["botocore.signers"].RequestSigner = object
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bootstrap"))
import bootstrap as b  # noqa: E402

# Any certificate will do: the test reads only its shape. The Python install's own CA file has one.
CERT = ssl.DER_cert_to_PEM_cert(bytes(range(256)) * 3)
PUBLIC = "-----BEGIN CERTIFICATE-----\nPUBLICROOTS\n-----END CERTIFICATE-----\n"


class Kube:
    def __init__(self):
        self.objs = {}

    def apply(self, o):
        self.objs[(o["kind"], o["metadata"]["name"])] = o

    def delete(self, kind, name, namespace=b.NS):
        self.objs.pop((kind, name), None)


def props(ca=""):
    return {"ModelProvider": "gateway", "ModelGatewayUrl": "https://litellm.internal.example/v1", "Model": "m",
            "ModelGatewayCaCert": ca, "Region": "us-east-1", "Bucket": "b", "PublicUrl": "https://x.example"}


def body(pem):
    return "".join(pem.split("-----")[2].split())


class GatewayCa(unittest.TestCase):
    def setUp(self):
        f = tempfile.NamedTemporaryFile("w", suffix=".pem", delete=False)
        f.write(PUBLIC)
        f.close()
        self.addCleanup(os.unlink, f.name)
        sys.modules["certifi"] = types.SimpleNamespace(where=lambda: f.name)
        self.addCleanup(sys.modules.pop, "certifi", None)

    def test_a_pem_whose_lines_the_form_joined_is_read_back_as_pem(self):
        for given in (CERT, " ".join(CERT.split()), "".join(CERT.split("\n")), "  " + CERT + CERT + "\n"):
            pem = b.gateway_ca_pem(props(given))
            self.assertTrue(pem.startswith("-----BEGIN CERTIFICATE-----\n"), given)
            self.assertEqual(body(pem), body(CERT))
            self.assertTrue(all(len(line) <= 64 for line in pem.splitlines()))
        self.assertEqual(b.gateway_ca_pem(props(CERT + CERT)).count("BEGIN CERTIFICATE"), 2)

    def test_text_that_is_not_a_certificate_is_refused(self):
        with self.assertRaises(ValueError):
            b.gateway_ca_pem(props("-----BEGIN CERTIFICATE-----not*base64-----END CERTIFICATE-----"))
        with self.assertRaises(ValueError):
            b.gateway_ca_pem(props("just text"))

    def test_the_engine_trusts_the_gateway_ca_beside_the_public_ones(self):
        kube = Kube()
        ca_hash = b.gateway_ca(kube, props(" ".join(CERT.split())))
        bundle = kube.objs[("ConfigMap", "memstore-ca")]["data"]["ca.pem"]
        self.assertTrue(bundle.startswith(PUBLIC.rstrip("\n")))
        self.assertIn(body(CERT), "".join(bundle.split()))
        self.assertTrue(ca_hash)

        d = b.engine_deployment(props(CERT), "repo/engine@sha256:x", "", ca_hash=ca_hash)
        pod = d["spec"]["template"]
        engine = pod["spec"]["containers"][0]
        self.assertIn({"name": "SSL_CERT_FILE", "value": b.CA_BUNDLE}, engine["env"])
        self.assertIn({"name": "gateway-ca", "mountPath": "/etc/memstore-ca", "readOnly": True},
                      engine["volumeMounts"])
        self.assertIn({"name": "gateway-ca", "configMap": {"name": "memstore-ca"}}, pod["spec"]["volumes"])
        # A new CA is a new hash, so the engine rolls and reads it.
        self.assertEqual(pod["metadata"]["annotations"]["memstore.ampup.ai/gateway-ca"], ca_hash)

    def test_without_a_ca_the_engine_keeps_its_system_roots_and_an_old_bundle_goes(self):
        kube = Kube()
        b.gateway_ca(kube, props(CERT))
        self.assertEqual(b.gateway_ca(kube, props("")), "")
        self.assertNotIn(("ConfigMap", "memstore-ca"), kube.objs)
        d = b.engine_deployment(props(), "repo/engine@sha256:x", "", key_hash="k")
        engine = d["spec"]["template"]["spec"]["containers"][0]
        self.assertFalse([v for v in engine["env"] if v["name"] == "SSL_CERT_FILE"])
        self.assertFalse([m for m in engine["volumeMounts"] if m["name"] == "gateway-ca"])
        self.assertEqual(d["spec"]["template"]["metadata"]["annotations"], {"memstore.ampup.ai/model-key": "k"})


REGION_ZONES = ["us-east-1a", "us-east-1b", "us-east-1c", "us-east-1d", "us-east-1e", "us-east-1f"]
SERVICE = "com.amazonaws.vpce.us-east-1.vpce-svc-1"


class Ec2:
    def __init__(self, service_zones=None):
        self.service_zones = service_zones

    def describe_vpc_endpoint_services(self, ServiceNames):
        if self.service_zones is None:
            raise RuntimeError("InvalidServiceName")
        return {"ServiceDetails": [{"ServiceName": ServiceNames[0], "AvailabilityZones": self.service_zones}]}


class Zones(unittest.TestCase):
    def pick(self, service_zones, request="Create", physical=""):
        b.boto3.client = lambda *a, **k: Ec2(service_zones)
        props = {"Region": "us-east-1", "AccountId": "123456789012", "Zones": REGION_ZONES, "EndpointService": SERVICE}
        return b.zones(request, props, physical)

    def test_the_endpoint_goes_in_zones_the_service_is_in(self):
        self.assertEqual(self.pick(["us-east-1a", "us-east-1d", "us-east-1f"]),
                         {"A": "us-east-1a", "B": "us-east-1d", "ACidr": "10.42.160.0/24", "BCidr": "10.42.167.0/24"})

    def test_its_subnets_never_overlap_the_clusters(self):
        # The cluster's subnets end at 10.42.159.255; the last zone's second slot is still inside the VPC.
        z = self.pick(["us-east-1e", "us-east-1f"])
        self.assertEqual((z["ACidr"], z["BCidr"]), ("10.42.168.0/24", "10.42.171.0/24"))

    def test_a_service_in_one_zone_is_refused_with_what_to_do(self):
        with self.assertRaisesRegex(ValueError, "add zones to the service's load balancer"):
            self.pick(["us-east-1c"])

    def test_a_service_that_does_not_allow_the_account_is_named(self):
        with self.assertRaisesRegex(ValueError, "allow arn:aws:iam::123456789012:root"):
            self.pick(None)

    def test_an_update_keeps_zones_the_service_still_covers_in_their_slots(self):
        z = self.pick(["us-east-1b", "us-east-1c", "us-east-1d"], "Update", "zones/us-east-1d,us-east-1b")
        self.assertEqual((z["A"], z["B"]), ("us-east-1d", "us-east-1b"))

    def test_a_new_service_moves_only_the_zone_it_no_longer_covers_to_a_new_range(self):
        old = self.pick(["us-east-1a", "us-east-1b"])
        new = self.pick(["us-east-1b", "us-east-1c"], "Update", f"zones/{old['A']},{old['B']}")
        self.assertEqual((new["A"], new["B"]), ("us-east-1c", "us-east-1b"))
        self.assertEqual(new["BCidr"], old["BCidr"])
        self.assertNotIn(new["ACidr"], (old["ACidr"], old["BCidr"]))

    def test_delete_does_nothing(self):
        self.assertEqual(self.pick(None, "Delete", "zones/us-east-1a,us-east-1b"), {})


if __name__ == "__main__":
    unittest.main()
