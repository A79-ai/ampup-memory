"""
AllowedCidrs (memstore.yaml's Fence function, FenceKey, and bootstrap.py's /admin calls): CloudFront answers only the
allowed networks, the stack's own setup gets through by its pass, and the pass is never echoed.
Standard library only (boto3 is stubbed); the function's JavaScript runs in node when node is installed.
"""

import http.server
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import types
import unittest

for m in ("boto3", "botocore", "botocore.signers", "botocore.session"):
    sys.modules.setdefault(m, types.ModuleType(m))
sys.modules["botocore.signers"].RequestSigner = object
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "bootstrap"))
import bootstrap as b  # noqa: E402

TEMPLATE = open(os.path.join(HERE, "memstore.yaml")).read()


def function_code(cidrs, key):
    """The Fence function as CloudFormation's !Sub would write it."""
    block = TEMPLATE.split("      FunctionCode: !Sub\n        - |\n", 1)[1].split("        - Key: !GetAtt", 1)[0]
    code = "\n".join(line[10:] for line in block.splitlines())
    return code.replace("${AllowedCidrs}", cidrs).replace("${Key}", key)


def allowed_pattern():
    block = TEMPLATE.split("  AllowedCidrs:\n", 1)[1]
    raw = re.search(r'AllowedPattern: "(.*)"', block).group(1)
    return re.compile(raw.replace("\\\\", "\\"))


@unittest.skipUnless(shutil.which("node"), "node isn't installed")
class Fence(unittest.TestCase):
    def run_fn(self, cidrs, ip, headers=None, key="pass-123", method="POST", uri="/admin"):
        script = function_code(cidrs, key) + "\n" + (
            "var ev = {viewer: {ip: %s}, request: {method: %s, uri: %s, headers: %s}};\n"
            "var out = handler(ev);\n"
            "console.log(JSON.stringify({status: out.statusCode || 200, headers: out.headers || {}, "
            "body: out.body ? out.body.data : ''}));\n") % (json.dumps(ip), json.dumps(method), json.dumps(uri),
                                                           json.dumps(headers or {}))
        out = subprocess.run(["node", "-e", script], capture_output=True, text=True, check=True).stdout
        return json.loads(out)

    def test_an_allowed_network_reaches_the_engine(self):
        for ip in ("203.0.113.0", "203.0.113.77", "203.0.113.255", "198.51.100.7"):
            self.assertEqual(self.run_fn("203.0.113.0/24,198.51.100.7/32", ip)["status"], 200, ip)

    def test_anyone_else_gets_403_saying_why(self):
        for ip in ("203.0.114.0", "203.0.112.255", "198.51.100.8", "8.8.8.8"):
            out = self.run_fn("203.0.113.0/24,198.51.100.7/32", ip)
            self.assertEqual(out["status"], 403, ip)
            self.assertIn("AllowedCidrs", out["body"])
            self.assertIn(ip, out["body"])

    def test_a_range_given_with_host_bits_set_covers_its_whole_network(self):
        self.assertEqual(self.run_fn("10.1.2.3/16", "10.1.250.9")["status"], 200)
        self.assertEqual(self.run_fn("10.1.2.3/16", "10.2.0.1")["status"], 403)

    def test_the_stacks_own_pass_gets_through_and_is_not_forwarded(self):
        out = self.run_fn("203.0.113.0/24", "52.1.2.3", {"x-ampup-memory-fence": {"value": "pass-123"},
                                                         "authorization": {"value": "Bearer k"}})
        self.assertEqual(out["status"], 200)
        self.assertNotIn("x-ampup-memory-fence", out["headers"])
        self.assertIn("authorization", out["headers"])

    def test_the_pass_opens_post_admin_only(self):
        h = {"x-ampup-memory-fence": {"value": "pass-123"}}
        for method, uri in (("POST", "/mcp"), ("GET", "/admin"), ("POST", "/admin/x")):
            self.assertEqual(self.run_fn("203.0.113.0/24", "52.1.2.3", h, method=method, uri=uri)["status"], 403, uri)

    def test_a_wrong_pass_or_an_odd_address_is_refused(self):
        self.assertEqual(self.run_fn("203.0.113.0/24", "52.1.2.3",
                                     {"x-ampup-memory-fence": {"value": "guess"}})["status"], 403)
        self.assertEqual(self.run_fn("0.0.0.0/0", "2001:db8::1")["status"], 403)


class Parameter(unittest.TestCase):
    def test_ipv4_ranges_separated_by_commas(self):
        ok = allowed_pattern()
        for v in ("", "203.0.113.0/24", "203.0.113.0/24,198.51.100.7/32", "0.0.0.0/0", "10.0.0.0/8"):
            self.assertTrue(ok.fullmatch(v), v)
        for v in ("203.0.113.0", "203.0.113.0/33", "256.1.1.1/32", "203.0.113.0/24, 10.0.0.0/8", "2001:db8::/32",
                  "10.0.0.0/8,"):
            self.assertFalse(ok.fullmatch(v), v)

    def test_the_distribution_runs_the_function_only_with_allowed_cidrs(self):
        self.assertIn("Fenced: !Not [!Equals [!Ref AllowedCidrs, \"\"]]", TEMPLATE)
        self.assertIn("FunctionAssociations: !If\n            - Fenced", TEMPLATE)
        self.assertIn("FenceKey: !If [Fenced, !GetAtt FenceKey.Key, \"\"]", TEMPLATE)
        self.assertIn("IPV6Enabled: !If [Fenced, false, !Ref AWS::NoValue]", TEMPLATE)


class Admin(http.server.BaseHTTPRequestHandler):
    seen = []
    answers = []

    def do_POST(self):
        self.rfile.read(int(self.headers["content-length"]))
        Admin.seen.append({k.lower(): v for k, v in self.headers.items()})
        status, body = Admin.answers.pop(0) if Admin.answers else (200, {"ok": True})
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *a):
        pass


class AdminCalls(unittest.TestCase):
    def setUp(self):
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Admin)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        Admin.seen, Admin.answers = [], []
        sleep, b.time.sleep = b.time.sleep, lambda s: None
        self.addCleanup(setattr, b.time, "sleep", sleep)

    def test_admin_calls_carry_the_pass_only_when_fenced(self):
        b.admin_op(self.url, "admin-key", {"op": "x"}, b.time.time() + 60, "pass-123")
        b.admin_op(self.url, "admin-key", {"op": "x"}, b.time.time() + 60)
        self.assertEqual(Admin.seen[0].get("x-ampup-memory-fence"), "pass-123")
        self.assertNotIn("x-ampup-memory-fence", Admin.seen[1])

    def test_the_fences_403_is_waited_out_while_a_new_pass_reaches_the_edges(self):
        Admin.answers = [(403, "This AmpUp Memory install answers only its allowed networks (the stack's AllowedCidrs)")]
        self.assertEqual(b.admin_op(self.url, "k", {"op": "x"}, b.time.time() + 60, "p")[0], 200)
        self.assertEqual(len(Admin.seen), 2)

    def test_the_engines_own_403_is_not_retried(self):
        Admin.answers = [(403, {"error": "forbidden"})]
        self.assertEqual(b.admin_op(self.url, "k", {"op": "x"}, b.time.time() + 60, "p")[0], 403)
        self.assertEqual(len(Admin.seen), 1)


class Key(unittest.TestCase):
    def test_a_new_random_pass_hidden_from_the_stacks_events(self):
        sent = []
        respond, b.respond = b.respond, lambda *a, **kw: sent.append((a, kw))
        self.addCleanup(setattr, b, "respond", respond)

        class Ctx:
            def get_remaining_time_in_millis(self):
                return 60000

        ev = {"ResourceType": "Custom::FenceKey", "RequestType": "Create", "ResourceProperties": {},
              "LogicalResourceId": "FenceKey", "StackId": "s", "RequestId": "r", "ResponseURL": "u"}
        b.handler(ev, Ctx())
        b.handler(ev, Ctx())
        (a1, kw1), (a2, _) = sent
        self.assertEqual(a1[1], "SUCCESS")
        self.assertTrue(kw1["no_echo"])
        self.assertGreaterEqual(len(a1[3]["Key"]), 40)
        self.assertNotEqual(a1[3]["Key"], a2[3]["Key"])


if __name__ == "__main__":
    unittest.main()
