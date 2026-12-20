"""
A model gateway with its own CA (bootstrap.py `gateway_ca`): the engine trusts that CA beside the public ones, whatever
CloudFormation's form did to the PEM's lines, and a stack without one keeps its system roots. Standard library only:
boto3 and botocore are stubbed and Kubernetes is a fake.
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


if __name__ == "__main__":
    unittest.main()
