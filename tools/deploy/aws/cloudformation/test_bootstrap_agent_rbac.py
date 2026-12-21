"""
The deployment agent's objects (bootstrap.py `agent_objects`): rotate_key needs the agent to write the deployment
credential's Secret, and nothing else of the namespace's Secrets. Its Role may only patch the one Secret
`memstore-deployment`, by name; an admission policy lets that patch change the key in `deployment.key` and nothing
else (deployment.json, with the control plane and the deployment's id, stays byte for byte); the agent is told which
Secret that is; and both mounts of it are whole volumes (a subPath mount is never brought up to date, so a rotated key
would never reach the engine). The policy's CEL was run against a real API server (minikube, Kubernetes 1.32) as the
agent's service account; here its shape is held. Standard library only: boto3 and botocore are stubbed.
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

PROPS = {"Repository": "123456789012.dkr.ecr.us-east-1.amazonaws.com/memstore", "RegistryAuth": "ecr",
         "Region": "us-east-1"}


def objects():
    return {(o["kind"], o["metadata"]["name"]): o
            for o in b.agent_objects(PROPS, PROPS["Repository"] + ":1@sha256:" + "0" * 64)}


def one(kind, name=None):
    found = [o for (k, n), o in objects().items() if k == kind and (name is None or n == name)]
    assert len(found) == 1, (kind, name, found)
    return found[0]


class AgentRbac(unittest.TestCase):
    def test_the_agent_may_write_the_credential_secret_and_no_other(self):
        rules = one("Role")["rules"]
        secrets = [r for r in rules if "secrets" in r["resources"]]
        self.assertEqual(len(secrets), 1, rules)
        self.assertEqual(secrets[0]["apiGroups"], [""])
        self.assertEqual(secrets[0]["resources"], ["secrets"])
        self.assertEqual(secrets[0]["resourceNames"], ["memstore-deployment"])
        self.assertEqual(secrets[0]["verbs"], ["patch"])
        # Nothing it could use to read or make others: no get, list, watch, create or delete, and no wildcard.
        for r in rules:
            self.assertTrue(r.get("resourceNames"), r)
            self.assertNotIn("*", r["verbs"] + r["resources"] + r["apiGroups"])
            self.assertFalse({"list", "watch", "create", "delete", "deletecollection", "update"} & set(r["verbs"]), r)
            if "secrets" in r["resources"]:
                self.assertNotIn("get", r["verbs"])

    def test_the_deployment_rule_is_unchanged(self):
        rules = one("Role")["rules"]
        self.assertIn({"apiGroups": ["apps"], "resources": ["deployments"], "resourceNames": ["memstore"],
                       "verbs": ["get", "patch"]}, rules)

    def test_the_agent_is_told_the_secret_and_keeps_its_rotation_on_its_own_volume(self):
        agent = one("Deployment")["spec"]["template"]["spec"]
        env = {e["name"]: e.get("value") for e in agent["containers"][0]["env"]}
        self.assertEqual(env["AMPUP_MEMORY_AGENT_CREDENTIAL_SECRET"], "memstore-deployment")
        # The pending key is kept beside the state file: on the PVC, not the read-only credential mount.
        state_dir = os.path.dirname(env["AMPUP_MEMORY_AGENT_STATE"])
        mounts = {m["mountPath"]: m for m in agent["containers"][0]["volumeMounts"]}
        volumes = {v["name"]: v for v in agent["volumes"]}
        self.assertEqual(volumes[mounts[state_dir]["name"]]["persistentVolumeClaim"]["claimName"],
                         "memstore-agent-state")
        # The credential's file name is the Secret's key the new key is written under.
        cred = env["AMPUP_MEMORY_DEPLOYMENT_CREDENTIAL"]
        self.assertEqual(os.path.basename(cred), "deployment.json")
        mount = mounts[os.path.dirname(cred)]
        self.assertEqual(volumes[mount["name"]]["secret"]["secretName"], "memstore-deployment")

    def test_both_mounts_of_the_credential_are_brought_up_to_date(self):
        engine = b.engine_deployment({**PROPS, "PublicUrl": "https://m.example.com", "Bucket": "b",
                                      "ModelProvider": "bedrock", "BedrockModel": "m", "Auth0Issuer": ""},
                                     "img", "p")["spec"]["template"]["spec"]
        agent = one("Deployment")["spec"]["template"]["spec"]
        for pod in (engine, agent):
            names = {v["name"] for v in pod["volumes"]
                     if v.get("secret", {}).get("secretName") == "memstore-deployment"}
            self.assertEqual(len(names), 1)
            for m in pod["containers"][0]["volumeMounts"]:
                if m["name"] in names:
                    self.assertNotIn("subPath", m, "a subPath mount never sees a rotated key")
                    self.assertEqual(m["mountPath"], "/etc/memstore")

    def test_the_deployment_policy_does_not_match_secrets(self):
        policy = one("ValidatingAdmissionPolicy", "memstore-agent-limits")
        for rule in policy["spec"]["matchConstraints"]["resourceRules"]:
            self.assertNotIn("secrets", rule["resources"])

    def test_a_policy_lets_the_agent_change_only_the_key_of_the_credential_secret(self):
        policy = one("ValidatingAdmissionPolicy", "memstore-agent-credential")
        binding = one("ValidatingAdmissionPolicyBinding", "memstore-agent-credential")
        self.assertEqual(binding["spec"], {"policyName": "memstore-agent-credential", "validationActions": ["Deny"]})
        spec = policy["spec"]
        self.assertEqual(spec["failurePolicy"], "Fail")
        self.assertEqual(spec["matchConstraints"]["resourceRules"], [{
            "apiGroups": [""], "apiVersions": ["v1"], "operations": ["CREATE", "UPDATE", "DELETE"],
            "resources": ["secrets"], "resourceNames": ["memstore-deployment"]}])
        self.assertEqual([c["expression"] for c in spec["matchConditions"]],
                         [f'request.userInfo.username == "system:serviceaccount:{b.NS}:memstore-agent"'])
        rules = [v["expression"] for v in spec["validations"]]
        text = " ".join(rules)
        # Only an update, of this Secret, in this namespace.
        self.assertIn('request.operation == "UPDATE"', rules[0])
        self.assertIn(f'object.metadata.namespace == "{b.NS}"', rules[0])
        self.assertIn('object.metadata.name == "memstore-deployment"', rules[0])
        # Metadata and type as they were.
        for f in ("labels", "annotations", "finalizers", "ownerReferences"):
            self.assertIn(f"object.metadata.{f}", text)
        self.assertIn("object.type", text)
        # Every data key but deployment.key kept byte for byte (deployment.json among them), none added or removed,
        # and deployment.key present and shaped like a key.
        self.assertIn('variables.oldData.all(d, d == "deployment.key" || (d in variables.newData && '
                      "variables.newData[d] == variables.oldData[d]))", text)
        self.assertIn('variables.newData.all(d, d == "deployment.key" || d in variables.oldData)', text)
        self.assertIn('"deployment.key" in variables.newData', text)
        for shape in b.KEY_DATA_SHAPES:
            self.assertIn(shape, text)
        # Nothing names deployment.json as changeable.
        self.assertNotIn('d == "deployment.json"', text)

    def test_the_key_shapes_take_a_key_in_either_form_and_nothing_else(self):
        import base64
        import re
        key = base64.b64encode(bytes(range(32))).decode()
        self.assertEqual(len(key), 44)
        ok = lambda v: any(re.search(p, v) for p in b.KEY_DATA_SHAPES)  # noqa: E731
        self.assertTrue(ok(key))
        self.assertTrue(ok(base64.b64encode(key.encode()).decode()))
        for bad in ("", "x", key[:-1], key + "A", '{"control_plane": "https://x"}'):
            self.assertFalse(ok(bad), bad)
            self.assertFalse(ok(base64.b64encode(bad.encode()).decode()), bad)

    def test_a_deleted_stack_takes_both_policies_with_it(self):
        deleted = []

        class Kube:
            def __init__(self, *a):
                pass

            def delete(self, kind, name, namespace=None):
                deleted.append((kind, name))

        real, b.Kube = b.Kube, Kube
        real_ingress, b.cloudfront_ingress = b.cloudfront_ingress, lambda *a: None
        try:
            b.kube_engine("Delete", {"ClusterName": "c", "Region": "r"}, 0)
        finally:
            b.Kube, b.cloudfront_ingress = real, real_ingress
        for name in ("memstore-agent-limits", "memstore-agent-credential"):
            for kind in ("ValidatingAdmissionPolicyBinding", "ValidatingAdmissionPolicy"):
                self.assertIn((kind, name), deleted)


if __name__ == "__main__":
    unittest.main()
