# /// script
# dependencies = ["cryptography", "pyjwt"]
# ///
"""A tiny OIDC provider for local tests: RS256 ID tokens with a groups claim.

Usage: mock_idp.py <port> <persona-file>. /authorize auto-approves as the persona named in <persona-file> and
redirects straight back with a code, so `join --no-browser` plus a curl of the printed URL completes a sign-in. ID
tokens live MOCK_IDP_TTL seconds (default 120). Personas: name -> (email, groups).
"""
import base64, json, os, sys, time, uuid, urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import jwt
from cryptography.hazmat.primitives.asymmetric import rsa

PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 9400
ISS = f"http://127.0.0.1:{PORT}"
TTL = int(os.environ.get("MOCK_IDP_TTL", "120"))
PERSONA_FILE = sys.argv[2]
PERSONAS = {
    "admin": ("admin@example.com", ["mem-admins"]),
    "eng": ("eng1@example.com", ["engineering"]),
    "sales": ("sales1@example.com", ["sales"]),
    "dom": ("dana@example.org", []),
}
key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
pub = key.public_key().public_numbers()
b64 = lambda n: base64.urlsafe_b64encode(n.to_bytes((n.bit_length() + 7) // 8, "big")).rstrip(b"=").decode()
JWK = {"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256", "n": b64(pub.n), "e": b64(pub.e)}
codes, refresh = {}, {}


def id_token(persona, aud):
    email, groups = PERSONAS[persona]
    now = int(time.time())
    claims = {"iss": ISS, "sub": f"sub-{persona}", "aud": aud, "iat": now, "exp": now + TTL,
              "email": email, "email_verified": True, "groups": groups}
    return jwt.encode(claims, key, algorithm="RS256", headers={"kid": "k1"})


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        sys.stderr.write("idp: " + (a[0] % a[1:]) + "\n")

    def send(self, code, body, ctype="application/json", headers=()):
        self.send_response(code)
        for k, v in headers:
            self.send_header(k, v)
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        q = dict(urllib.parse.parse_qsl(u.query))
        if u.path == "/.well-known/openid-configuration":
            return self.send(200, {"issuer": ISS, "authorization_endpoint": f"{ISS}/authorize",
                                   "token_endpoint": f"{ISS}/token", "jwks_uri": f"{ISS}/jwks",
                                   "response_types_supported": ["code"], "subject_types_supported": ["public"],
                                   "id_token_signing_alg_values_supported": ["RS256"]})
        if u.path == "/jwks":
            return self.send(200, {"keys": [JWK]})
        if u.path == "/authorize":
            persona = open(PERSONA_FILE).read().strip()
            code = uuid.uuid4().hex
            codes[code] = (persona, q["client_id"], q.get("code_challenge"))
            loc = q["redirect_uri"] + "?" + urllib.parse.urlencode({"code": code, "state": q["state"]})
            return self.send(302, b"", headers=[("location", loc)])
        self.send(404, {"error": "not found"})

    def do_POST(self):
        n = int(self.headers.get("content-length", 0))
        f = dict(urllib.parse.parse_qsl(self.rfile.read(n).decode()))
        if self.path != "/token":
            return self.send(404, {"error": "not found"})
        if f.get("grant_type") == "authorization_code":
            persona, client, _ = codes.pop(f["code"])
        elif f.get("grant_type") == "refresh_token" and f.get("refresh_token") in refresh:
            persona, client = refresh[f["refresh_token"]]
        else:
            return self.send(400, {"error": "invalid_grant"})
        r = uuid.uuid4().hex
        refresh[r] = (persona, client)
        tok = id_token(persona, client)
        self.send(200, {"access_token": tok, "id_token": tok, "refresh_token": r, "token_type": "Bearer",
                        "expires_in": TTL})


ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
