"""Local JWKS and upstream HTTP fixture. The HMAC key is public test data."""
import base64
import hashlib
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/jwks.json":
            # Public deterministic fixture material, not a deployment credential.
            key = base64.urlsafe_b64encode(
                hashlib.sha256(b"mcp-js NixOS JWT fixture").digest()
            ).rstrip(b"=").decode()
            body = {"keys": [{"kty": "oct", "kid": "nixos-test", "alg": "HS256", "k": key}]}
        else:
            body = {"path": self.path, "injected": self.headers.get("X-Upstream-Token")}
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", 8081), Handler).serve_forever()
