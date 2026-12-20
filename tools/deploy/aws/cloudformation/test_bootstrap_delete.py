"""
The stack's delete (bootstrap.py `delete_base`): it retires the deployment with the control plane before the namespace
that holds its credential goes, and nothing about retiring ever stands in a delete's way. Standard library only: boto3
and botocore are stubbed, Kubernetes is a fake, and time is a clock that only moves when the code sleeps.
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


class Clock:
    now = 1_000_000.0

    def time(self):
        return Clock.now

    def sleep(self, s):
        Clock.now += s


b.time = Clock()

ENGINE = {"spec": {"template": {"spec": {"containers": [{"name": "memstore", "image": "repo/engine:running"}]}}}}


class Kube:
    """The objects there are, and what was created and deleted in turn; a Job's outcome once it exists."""

    def __init__(self, enrolled=True, outcome="succeeded", engine=True, create_fails=False):
        self.objs = {("Namespace", b.NS): {}}
        if enrolled:
            self.objs[("Secret", "memstore-deployment")] = {}
        if engine:
            self.objs[("Deployment", "memstore")] = ENGINE
        self.outcome, self.create_fails, self.log = outcome, create_fails, []

    def get(self, kind, name, namespace=None):
        o = self.objs.get((kind, name))
        if kind == "Job" and o is not None and self.outcome:
            o.setdefault("status", {})[self.outcome] = 1
        return o

    def create_if_absent(self, o):
        if self.create_fails:
            raise RuntimeError("forbidden")
        self.log.append(("create", o["kind"], o["metadata"]["name"]))
        self.objs[(o["kind"], o["metadata"]["name"])] = o

    def delete(self, kind, name, namespace=None):
        self.log.append(("delete", kind, name))
        self.objs.pop((kind, name), None)

    def wait_gone(self, *a, **k):
        pass


PROPS = {"EngineImage": "repo/engine:launched"}


def delete(kube):
    start = Clock.now
    b.delete_base(kube, PROPS, Clock.now + 600)
    return Clock.now - start


class DeleteRetires(unittest.TestCase):
    def test_retires_before_the_namespace_goes_with_the_running_engine_image(self):
        k = Kube()
        delete(k)
        self.assertLess(k.log.index(("create", "Job", "memstore-retire")), k.log.index(("delete", "Namespace", b.NS)))

    def test_uses_the_image_the_engine_runs_not_the_launch_parameter(self):
        k = Kube()
        created = {}
        orig = k.create_if_absent
        k.create_if_absent = lambda o: (created.setdefault(o["metadata"]["name"], o), orig(o))
        delete(k)
        image = created["memstore-retire"]["spec"]["template"]["spec"]["containers"][0]["image"]
        self.assertEqual(image, "repo/engine:running")

    def test_falls_back_to_the_launch_image_without_an_engine(self):
        k = Kube(engine=False)
        created = {}
        orig = k.create_if_absent
        k.create_if_absent = lambda o: (created.setdefault(o["metadata"]["name"], o), orig(o))
        delete(k)
        image = created["memstore-retire"]["spec"]["template"]["spec"]["containers"][0]["image"]
        self.assertEqual(image, "repo/engine:launched")

    def test_an_install_never_enrolled_has_nothing_to_retire(self):
        k = Kube(enrolled=False)
        delete(k)
        self.assertNotIn(("create", "Job", "memstore-retire"), k.log)
        self.assertIn(("delete", "Namespace", b.NS), k.log)

    def test_a_failed_retire_still_deletes(self):
        k = Kube(outcome="failed")
        delete(k)
        self.assertIn(("delete", "Namespace", b.NS), k.log)

    def test_a_retire_that_never_finishes_is_given_up_within_its_bound(self):
        k = Kube(outcome=None)
        took = delete(k)
        self.assertIn(("delete", "Namespace", b.NS), k.log)
        self.assertLessEqual(took, b.RETIRE_SECS + 30)

    def test_a_retire_kubernetes_refuses_still_deletes(self):
        k = Kube(create_fails=True)
        delete(k)
        self.assertIn(("delete", "Namespace", b.NS), k.log)


if __name__ == "__main__":
    unittest.main()
