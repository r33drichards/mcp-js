"""Test WCGI JWT authentication with an ephemeral OpenSSL signing key."""

import base64
import json
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

from smoke import call, cgi, payload, request


PING = request(1, "ping", {})
ISSUER = "https://issuer.example"
AUDIENCE = "mcp-js"


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def jwks(*keys):
    return json.dumps({"keys": keys})


class JwtFixture:
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.keyfile = Path(directory.name) / "test.pem"
        subprocess.run(["openssl", "genrsa", "-out", cls.keyfile, "2048"], check=True)
        modulus = subprocess.check_output(
            ["openssl", "rsa", "-in", cls.keyfile, "-noout", "-modulus"], text=True
        )
        cls.key = {
            "kty": "RSA", "alg": "RS256", "use": "sig", "kid": "test",
            "n": b64(bytes.fromhex(modulus.split("=")[1])), "e": "AQAB",
        }
        cls.config = {
            "MCP_JS_JWKS": jwks(cls.key),
            "MCP_JS_ISSUER": ISSUER,
            "MCP_JS_AUDIENCE": AUDIENCE,
        }

    def sign(self, *, kid="test", alg="RS256", **overrides):
        header = {"alg": alg, "kid": kid}
        claims = {"iss": ISSUER, "aud": AUDIENCE, "exp": int(time.time()) + 600, **overrides}
        signing_input = ".".join(b64(json.dumps(part).encode()) for part in (header, claims))
        signature = subprocess.check_output(
            ["openssl", "dgst", "-sha256", "-sign", self.keyfile],
            input=signing_input.encode("ascii"),
        )
        return f"{signing_input}.{b64(signature)}"


class JwtTest(JwtFixture, unittest.TestCase):
    def test_signed_jwt(self):
        for aud in (AUDIENCE, ["other", AUDIENCE]):
            token = self.sign(aud=aud, nbf=int(time.time()) - 10)
            status, _ = cgi(PING, token=None, bearer=token, **self.config)
            self.assertEqual(status, 200)

    def test_verified_claims_reach_policy(self):
        policy = """
        package mcp.wasi
        default allow := false
        allow if { input.claims.sub == "test" }
        """
        code = "console.log(42)"
        config = {**self.config, "MCP_JS_POLICY": policy}
        for subject in ("test", "other"):
            with self.subTest(subject=subject):
                bearer = self.sign(sub=subject)
                status, body = cgi(call(1, code=code), bearer=bearer, **config)
                self.assertEqual(status, 200)
                reply = json.loads(body)
                status, body = cgi(
                    json.dumps({"code": code}), path="/api/exec", bearer=bearer, **config
                )
                if subject == "test":
                    self.assertEqual(payload(reply)["output"], "42")
                    self.assertEqual(status, 200)
                    self.assertEqual(json.loads(body)["output"], "42")
                else:
                    self.assertEqual(reply["error"]["code"], -32003)
                    self.assertEqual(status, 403)

    def test_wrong_signature_or_claims(self):
        data, signature = self.sign().rsplit(".", 1)
        bad_signature = ("B" if signature[0] == "A" else "A") + signature[1:]
        self.assertEqual(cgi(PING, bearer=f"{data}.{bad_signature}", **self.config)[0], 401)
        for invalid in (
            {"kid": "other"}, {"kid": None}, {"alg": "RS512"}, {"iss": "wrong"},
            {"aud": "other"}, {"aud": None}, {"exp": None}, {"exp": int(time.time()) - 1},
            {"nbf": int(time.time()) + 600}, {"nbf": "invalid"},
        ):
            with self.subTest(invalid=invalid):
                self.assertEqual(cgi(PING, bearer=self.sign(**invalid), **self.config)[0], 401)

    def test_no_shared_token_fallback(self):
        # cgi defaults to a valid shared secret in both the environment and header.
        self.assertEqual(cgi(PING, **self.config)[0], 401)
        self.assertEqual(cgi(PING, MCP_JS_ISSUER=ISSUER)[0], 503)
        for invalid in (
            "bad JSON", jwks(), jwks(self.key, self.key),
            jwks({**self.key, "use": "enc"}), jwks({**self.key, "alg": "PS256"}),
        ):
            config = {**self.config, "MCP_JS_JWKS": invalid}
            self.assertEqual(cgi(PING, **config)[0], 503)


if __name__ == "__main__":
    unittest.main()
