"""
The model provider, checked before the cluster is made (bootstrap.py `model_check`): a Bedrock model the account
can't use, a key OpenRouter or the gateway refuses, or a model the gateway doesn't have fails with what to do; a
provider that is only busy passes; a gateway only the VPC reaches is skipped; a running install isn't checked; the key
never shows in a failure. Standard library only: boto3 and botocore are stubbed, Bedrock, EKS and Secrets Manager are
fakes, and the gateway is a local HTTP server.
"""

import http.server
import json
import os
import sys
import threading
import types
import unittest

for m in ("boto3", "botocore", "botocore.signers", "botocore.session", "botocore.config"):
    sys.modules.setdefault(m, types.ModuleType(m))
sys.modules["botocore.signers"].RequestSigner = object
sys.modules["botocore.config"].Config = lambda **kw: kw
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "bootstrap"))
import bootstrap as b  # noqa: E402

KEY = "sk-test-0123456789abcdef"


class AwsError(Exception):
    def __init__(self, code, message=""):
        super().__init__(f"{code}: {message}")
        self.response = {"Error": {"Code": code, "Message": message}}


class ConnectTimeoutError(Exception):
    pass


class Aws:
    """boto3.client for EKS, Secrets Manager and Bedrock: `bedrock` is what each Converse call raises, in turn (None
    answers)."""

    def __init__(self, cluster=False, bedrock=(None,)):
        self.cluster, self.bedrock, self.calls = cluster, list(bedrock), []

    def client(self, service, region_name=None, config=None):
        return types.SimpleNamespace(
            describe_cluster=self.describe_cluster,
            get_secret_value=lambda SecretId: {"SecretString": KEY},
            converse=self.converse)

    def describe_cluster(self, name):
        if not self.cluster:
            raise AwsError("ResourceNotFoundException")
        return {"cluster": {}}

    def converse(self, **kw):
        self.calls.append(kw)
        err = self.bedrock.pop(0) if len(self.bedrock) > 1 else self.bedrock[0]
        if err:
            raise err
        return {}


class Gateway(http.server.BaseHTTPRequestHandler):
    answer = (200, {})
    seen = []
    location = None

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        Gateway.seen.append((self.path, self.headers.get("authorization"), body))
        status, out = Gateway.answer
        data = json.dumps(out).encode()
        self.send_response(status)
        if Gateway.location:
            self.send_header("location", Gateway.location)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *a):
        pass


def props(**kw):
    return {"Region": "us-east-1", "ClusterName": "memstore", "ModelProvider": "bedrock",
            "BedrockModel": "us.anthropic.claude-haiku-4-5-20251001-v1:0", **kw}


class Base(unittest.TestCase):
    def use(self, aws):
        self.aws = aws
        b.boto3.client = aws.client
        self.addCleanup(lambda: setattr(b.boto3, "client", None))

    def refused(self, p, *words, deadline=10 ** 12):
        with self.assertRaises(ValueError) as e:
            b.model_check("Create", p, deadline)
        for w in words:
            self.assertIn(w, str(e.exception))
        self.assertNotIn(KEY, str(e.exception))
        return str(e.exception)


class Bedrock(Base):
    def test_a_model_the_account_can_use_passes_with_one_token(self):
        self.use(Aws())
        self.assertEqual(b.model_check("Create", props(), 10 ** 12), {"Checked": "yes"})
        self.assertEqual(self.aws.calls[0]["modelId"], props()["BedrockModel"])
        self.assertEqual(self.aws.calls[0]["inferenceConfig"], {"maxTokens": 1})

    def test_model_access_not_enabled_says_where_to_turn_it_on(self):
        self.use(Aws(bedrock=[AwsError("AccessDeniedException",
                                       "You don't have access to the model with the specified model ID.")]))
        self.refused(props(), "Bedrock model access for us.anthropic.claude-haiku-4-5-20251001-v1:0 isn't enabled "
                     "in us-east-1", "Model access", "launch again", "specified model ID")

    def test_a_role_iam_refuses_is_retried_then_named_as_permissions(self):
        denied = AwsError("AccessDeniedException", "User: arn:aws:sts::000000000000:assumed-role/r is not "
                          "authorized to perform: bedrock:InvokeModel")
        self.use(Aws(bedrock=[denied, None]))
        b.time.sleep, sleep = (lambda s: None), b.time.sleep
        self.addCleanup(setattr, b.time, "sleep", sleep)
        self.assertEqual(b.model_check("Create", props(), 10 ** 12), {"Checked": "yes"})
        self.use(Aws(bedrock=[denied]))
        self.refused(props(), "may not invoke", "SCP", deadline=0)

    def test_an_unsubmitted_use_case_form_is_named_whatever_the_code(self):
        for code in ("ResourceNotFoundException", "AccessDeniedException", "ValidationException"):
            self.use(Aws(bedrock=[AwsError(code, "Model use case details have not been submitted for this account. "
                                                 "Fill out the Anthropic use case details form before using the model.")]))
            msg = self.refused(props(), "use case form", "Model access", "15 minutes", "launch again")
            self.assertNotIn("cross-region", msg)

    def test_a_profile_the_region_does_not_offer_is_named(self):
        self.use(Aws(bedrock=[AwsError("ValidationException", "The provided model identifier is invalid.")]))
        self.refused(props(BedrockModel="eu.anthropic.x-v1:0"), "BedrockModel eu.anthropic.x-v1:0 can't be used")

    def test_a_busy_bedrock_passes(self):
        self.use(Aws(bedrock=[AwsError("ThrottlingException", "Too many requests")]))
        self.assertEqual(b.model_check("Create", props(), 10 ** 12), {"Checked": "yes"})

    def test_no_answer_in_time_says_so(self):
        self.use(Aws(bedrock=[ConnectTimeoutError("Connect timeout on endpoint URL")]))
        self.refused(props(), "didn't answer within")


class Gateways(Base):
    def setUp(self):
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Gateway)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        Gateway.seen = []
        self.use(Aws())

    def gw(self, **kw):
        return props(ModelProvider="gateway", ModelGatewayUrl=f"http://127.0.0.1:{self.server.server_port}/v1/",
                     Model="claude-haiku", ModelKeySecret="arn:secret", **kw)

    def test_a_gateway_that_answers_passes_and_is_called_as_the_engine_calls_it(self):
        Gateway.answer = (200, {"choices": []})
        self.assertEqual(b.model_check("Create", self.gw(), 10 ** 12), {"Checked": "yes"})
        path, auth, body = Gateway.seen[0]
        self.assertEqual((path, auth, body["model"], body["max_tokens"]),
                         ("/v1/chat/completions", f"Bearer {KEY}", "claude-haiku", 1))

    def test_a_refused_key_fails_without_showing_it(self):
        Gateway.answer = (401, {"error": {"message": f"Authentication Error, Invalid proxy server token {KEY}"}})
        self.refused(self.gw(), "refuses ModelApiKey for claude-haiku", "HTTP 401")

    def test_a_model_the_gateway_does_not_have_is_named(self):
        Gateway.answer = (400, {"error": {"message": "Invalid model name passed in model=claude-haiku"}})
        self.refused(self.gw(), "has no model claude-haiku")

    def test_a_gateway_outage_is_not_a_refusal(self):
        Gateway.answer = (503, {"error": "upstream busy"})
        self.assertEqual(b.model_check("Create", self.gw(), 10 ** 12), {"Checked": "yes"})

    def test_a_gateway_that_does_not_answer_fails_in_the_stacks_own_vpc(self):
        down = self.gw()
        down["ModelGatewayUrl"] = "http://127.0.0.1:9/v1"
        self.refused(dict(down), "didn't answer", "ModelGatewayEndpointService")

    def test_in_your_own_vpc_the_key_is_never_sent_from_outside_it(self):
        p = self.gw(VpcId="vpc-0123456789abcdef0")
        self.assertEqual(b.model_check("Create", p, 10 ** 12), {"Checked": "no (gateway in your own VPC)"})
        self.assertEqual(Gateway.seen, [])

    def test_a_redirect_is_refused_and_not_followed(self):
        Gateway.answer = (307, {})
        Gateway.location = "http://127.0.0.1:9/elsewhere"
        self.addCleanup(lambda: setattr(Gateway, "location", None))
        self.refused(self.gw(), "redirect (HTTP 307)", "ModelGatewayUrl")
        self.assertEqual(len(Gateway.seen), 1)

    def test_a_privatelink_gateway_is_skipped(self):
        p = self.gw(EndpointService="com.amazonaws.vpce.us-east-1.vpce-svc-0123456789abcdef0")
        self.assertEqual(b.model_check("Create", p, 10 ** 12), {"Checked": "no (PrivateLink gateway)"})
        self.assertEqual(Gateway.seen, [])


class OpenRouter(Base):
    def answers(self, routes):
        calls = []

        def fake(method, url, key="", body=None, context=None):
            calls.append((url, key))
            return routes[url.rsplit("/api/v1/", 1)[1]]

        b.http, real = fake, b.http
        self.addCleanup(setattr, b, "http", real)
        return calls

    def test_a_good_key_and_model_pass(self):
        self.use(Aws())
        calls = self.answers({"key": (200, '{"data": {"limit_remaining": null}}'),
                              "models/anthropic/claude-haiku-4.5/endpoints": (200, "{}")})
        p = props(ModelProvider="openrouter", Model="anthropic/claude-haiku-4.5", ModelKeySecret="arn:secret")
        self.assertEqual(b.model_check("Create", p, 10 ** 12), {"Checked": "yes"})
        self.assertEqual(calls[0], ("https://openrouter.ai/api/v1/key", KEY))

    def test_a_refused_key_says_openrouter_refuses_it(self):
        self.use(Aws())
        self.answers({"key": (401, '{"error": {"message": "User not found.", "code": 401}}')})
        self.refused(props(ModelProvider="openrouter", ModelKeySecret="arn:secret"), "OpenRouter refuses ModelApiKey")

    def test_an_unknown_model_is_named(self):
        self.use(Aws())
        self.answers({"key": (200, '{"data": {}}'), "models/anthropic/nope/endpoints": (404, "{}")})
        self.refused(props(ModelProvider="openrouter", Model="anthropic/nope", ModelKeySecret="arn:secret"),
                     "OpenRouter has no model anthropic/nope")


class RunningInstall(Base):
    def test_a_running_install_is_not_checked_and_delete_does_nothing(self):
        self.use(Aws(cluster=True, bedrock=[AwsError("AccessDeniedException", "no")]))
        self.assertEqual(b.model_check("Create", props(), 10 ** 12), {"Checked": "no (the install is running)"})
        self.assertEqual(b.model_check("Delete", props(), 10 ** 12), {})
        self.assertEqual(self.aws.calls, [])


if __name__ == "__main__":
    unittest.main()
