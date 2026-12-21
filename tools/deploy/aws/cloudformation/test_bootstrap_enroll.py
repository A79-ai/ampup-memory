"""
The enrollment Job's refusal (bootstrap.py `enrollment_refusal`, `wait_enrolled`): a token the control plane refuses
fails the stack in the buyer's words, never as an engine crash, and a stack completes with a token only once enrolled.
Standard library only: boto3 and botocore are stubbed, and Kubernetes is a fake.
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

TOKEN = "enr_secret_token_value"
FAILED = {"status": {"conditions": [{"type": "Failed", "status": "True", "reason": "BackoffLimitExceeded"}]}}
RUNNING = {"status": {"active": 1}}


class Kube:
    def __init__(self, job=None, secret=False, log=""):
        self.objs = {}
        if job is not None:
            self.objs[("Job", "memstore-enroll")] = job
        if secret:
            self.objs[("Secret", "memstore-deployment")] = {}
        self.log = log

    def get(self, kind, name, namespace=b.NS):
        return self.objs.get((kind, name))

    def call(self, method, path, body=None, ctype=None):
        assert "app%3Dmemstore-enroll" in path
        pod = lambda name, at: {"metadata": {"name": name, "creationTimestamp": f"2026-01-01T00:0{at}:00Z"}}
        return 200, {"items": [pod("memstore-enroll-old", 0), pod("memstore-enroll-new", 1)]}

    def text(self, path, timeout=30):
        assert "memstore-enroll-new/log?container=enroll" in path
        return self.log


def props(**kw):
    return {"EnrollmentToken": TOKEN, "ControlPlaneUrl": "https://cp.example", **kw}


class Refusal(unittest.TestCase):
    def test_a_refused_token_says_expired_or_used_and_how_to_get_another(self):
        kube = Kube(FAILED, log="Error: enroll refused (401 Unauthorized): null\n")
        why = b.enrollment_refusal(kube, props())
        self.assertIn("expired", why)
        self.assertIn("another stack used it", why)
        self.assertIn("new link", why)
        self.assertNotIn(TOKEN, why)
        with self.assertRaisesRegex(RuntimeError, "didn't enroll"):
            b.check_enrollment(kube, props())

    def test_too_many_enrollments_says_try_again(self):
        why = b.enrollment_refusal(Kube(FAILED, log="Error: enroll refused (429 Too Many Requests): \"x\"\n"),
                                   props())
        self.assertIn("few minutes", why)
        self.assertNotIn("expired", why)

    def test_an_unreachable_control_plane_is_not_called_a_bad_token(self):
        log = "Error: https://cp.example/v1/enroll\n\nCaused by:\n    error sending request: connection timed out\n"
        why = b.enrollment_refusal(Kube(FAILED, log=log), props())
        self.assertIn("couldn't reach", why)
        self.assertIn("connection timed out", why)
        self.assertNotIn("expired", why)

    def test_nothing_to_say_while_it_runs_once_enrolled_or_without_a_token(self):
        self.assertIsNone(b.enrollment_refusal(Kube(RUNNING), props()))
        self.assertIsNone(b.enrollment_refusal(Kube(FAILED, secret=True), props()))
        self.assertIsNone(b.enrollment_refusal(Kube(FAILED), props(EnrollmentToken="")))
        # KubeEngine knows only whether a token was given.
        self.assertIsNotNone(b.enrollment_refusal(Kube(FAILED, log="enroll refused (401)"),
                                                  {"EnrollmentGiven": "true"}))
        self.assertIsNone(b.enrollment_refusal(Kube(FAILED), {"EnrollmentGiven": "false"}))


class TerminationMessage(unittest.TestCase):
    def test_the_containers_last_lines_are_read_from_its_status_when_its_log_is_gone(self):
        kube = Kube(FAILED, log="")
        ended = {"terminated": {"exitCode": 1, "reason": "Error",
                                "message": "Error: enroll refused (401 Unauthorized): null\n"}}
        kube.call = lambda *a, **k: (200, {"items": [{"metadata": {"name": "memstore-enroll-new"}, "status": {
            "initContainerStatuses": [{"name": "enroll", "state": ended}]}}]})
        self.assertIn("expired", b.enrollment_refusal(kube, props()))

    def test_no_log_at_all_says_so_and_never_blames_the_network(self):
        kube = Kube(FAILED, log="")
        kube.call = lambda *a, **k: (200, {"items": [{"metadata": {"name": "memstore-enroll-new"}, "status": {
            "initContainerStatuses": [{"name": "enroll", "state": {"terminated": {"exitCode": 137,
                                                                                 "reason": "OOMKilled"}}}]}}]})
        why = b.enrollment_refusal(kube, props())
        self.assertIn("OOMKilled", why)
        self.assertNotIn("reach", why)

    def test_pods_gone_with_their_node_points_at_the_token_and_a_new_link(self):
        kube = Kube(FAILED, log="")
        kube.call = lambda *a, **k: (200, {"items": []})
        why = b.enrollment_refusal(kube, props())
        self.assertIn("left no record", why)
        self.assertIn("new link", why)
        self.assertNotIn("reach", why)


class WaitEnrolled(unittest.TestCase):
    def test_enrolled_or_no_token_returns_at_once(self):
        b.wait_enrolled(Kube(RUNNING, secret=True), props(), deadline=0)
        b.wait_enrolled(Kube(), {"EnrollmentGiven": "false"}, deadline=0)

    def test_a_refusal_fails_it(self):
        with self.assertRaisesRegex(RuntimeError, "expired"):
            b.wait_enrolled(Kube(FAILED, log="enroll refused (401 Unauthorized): null"), props(), deadline=0)

    def test_no_job_and_no_credential_says_to_update_with_a_new_token(self):
        with self.assertRaisesRegex(RuntimeError, "no enrollment is running"):
            b.wait_enrolled(Kube(), props(), deadline=0)

    def test_still_running_at_the_deadline_times_out(self):
        with self.assertRaisesRegex(TimeoutError, "didn't enroll in time"):
            b.wait_enrolled(Kube(RUNNING), props(), deadline=0)


if __name__ == "__main__":
    unittest.main()
