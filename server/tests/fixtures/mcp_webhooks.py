"""Loopback Events producer, HTTPS reverse proxy and recording HTTPS receiver.

The two TLS routes use an ephemeral test CA. This fixture computes and checks
Standard Webhooks signatures independently of the Rust implementation.
"""

import base64
import datetime
import hmac
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import ssl
import subprocess
import sys
import threading
import time
from urllib.parse import urlsplit
import uuid


def tls_context(directory):
    # Only the public CA certificate leaves this temporary directory.
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=directory, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    key = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    openssl("req", "-x509", *key, "-days", "1", "-subj", "/CN=test-ca",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign",
            "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-new", *key, "-subj", "/CN=127.0.0.1", "-keyout", "server.key",
            "-out", "server.csr")
    (directory / "extensions").write_text(
        "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n"
    )
    openssl("x509", "-req", "-in", "server.csr", "-days", "1", "-CA", "ca.pem",
            "-CAkey", "ca.key", "-CAcreateserial", "-extfile", "extensions", "-out", "server.pem")
    server = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    server.load_cert_chain(directory / "server.pem", directory / "server.key")
    return server


address = "127.0.0.1"
directory = Path(sys.argv[1])
consumer_keys = {n: bytes([n]) * 32 for n in [11, 12]}
record = {"subscribes": 0, "unsubscribes": 0, "challenges": 0, "attempts": []}
registration = None
proxy_port = None
blocked = True
reject_challenge = False
permanent_first = False
lease_ms = 300_000


def signature(key, message_id, timestamp, body):
    prefix = f"{message_id}.{timestamp}.".encode()
    digest = hmac.digest(key, prefix + body, "sha256")
    return "v1," + base64.b64encode(digest).decode()


def send(delivery, message_id, payload, corrupt=False):
    body = json.dumps(payload, indent=2).encode() + b"\n"
    stamp = str(int(time.time()))
    key = base64.b64decode(delivery["secret"].removeprefix("whsec_"), validate=True)
    headers = {
        "Content-Type": "application/json",
        "webhook-id": message_id,
        "webhook-timestamp": stamp,
        "webhook-signature": signature(key, message_id, stamp, body),
        "X-MCP-Subscription-Id": "source-registration",
    }
    client = http.client.HTTPSConnection(address, tls.server_port, context=trusted, timeout=5)
    client.request("POST", urlsplit(delivery["url"]).path, body.rstrip() if corrupt else body, headers)
    response = client.getresponse()
    return response.status, response.read()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def respond(self, body, status=200):
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        global blocked, proxy_port, reject_challenge, permanent_first, lease_ms
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if self.server is tls:
            if self.path == "/consumer":
                return self.receive(body)
            assert self.path.startswith("/mcp/events/webhooks/")
            relay = http.client.HTTPConnection(address, proxy_port, timeout=5)
            headers = {k: v for k, v in self.headers.items() if k.lower() != "host"}
            relay.request("POST", self.path, body, headers)
            response = relay.getresponse()
            return self.respond(response.read(), response.status)

        request = json.loads(body)
        if self.path == "/mcp":
            result = self.source(request["method"], request.get("params", {}))
            return self.respond({"jsonrpc": "2.0", "id": request["id"], "result": result})
        assert self.path == "/control"
        if "proxy" in request:
            proxy_port = request["proxy"]
        if "blocked" in request:
            blocked = request["blocked"]
        if "rejectChallenge" in request:
            reject_challenge = request["rejectChallenge"]
        if "permanentFirst" in request:
            permanent_first = request["permanentFirst"]
        if "leaseMs" in request:
            lease_ms = request["leaseMs"]
        if "payload" in request:
            status, _ = send(registration, request["id"], request["payload"],
                             request.get("corrupt", False))
            return self.respond(status)
        self.respond(record)

    def source(self, method, params):
        global registration
        if method == "server/discover":
            return {"resultType": "complete", "supportedVersions": ["2026-07-28"],
                    "capabilities": {"extensions": {"io.modelcontextprotocol/events": {}}},
                    "cacheScope": "private", "ttlMs": 0}
        if method == "events/list":
            return {"resultType": "complete", "events": [{
                "name": "issue", "description": "Issue changed", "delivery": ["webhook"],
                "inputSchema": {"type": "object"},
                "payloadSchema": {"type": "object", "required": ["state"]},
            }]}
        assert params["name"] == self.headers["Mcp-Name"] == "issue"
        delivery = params["delivery"]
        assert delivery["url"].startswith(origin + "/mcp/events/webhooks/")
        if method == "events/unsubscribe":
            assert delivery == {"url": registration["url"]}
            record["unsubscribes"] += 1
            return {"resultType": "complete"}
        assert method == "events/subscribe" and delivery["mode"] == "webhook"
        key = base64.b64decode(delivery["secret"].removeprefix("whsec_"), validate=True)
        assert 24 <= len(key) <= 64 and key not in consumer_keys.values()
        registration = delivery
        record["subscribes"] += 1
        # The receiver has not yet learned the source's subscription ID.
        nonce = uuid.uuid4().hex
        status, body = send(delivery, "msg_verification_" + nonce,
                            {"type": "verification", "challenge": nonce})
        assert 200 <= status < 300 and json.loads(body) == {"challenge": nonce}
        record["challenges"] += 1
        if record["subscribes"] == 1:
            # The first delivery races the source's subscribe response. Change
            # only whitespace to check authentication covers the raw bytes.
            event = {"eventId": "first", "name": "issue", "timestamp": "2026-08-01T12:00:00Z",
                     "data": {"state": "open"}, "cursor": "after-first"}
            record["corrupt"] = send(delivery, "msg_first", event, corrupt=True)[0]
            record["early"] = send(delivery, "msg_first", event)[0]
            record["duplicate"] = send(delivery, "msg_first", event)[0]
        ttl = min(params.get("ttlMs") or 300_000, lease_ms)
        expiry = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(milliseconds=ttl)
        return {"resultType": "complete", "refreshBefore": expiry.isoformat(),
                "id": "source-registration", "cursor": "initial", "truncated": False}

    def receive(self, body):
        assert self.headers.get_content_type() == "application/json"
        assert self.headers.get("Authorization") is None
        message_id = self.headers["webhook-id"]
        stamp = self.headers["webhook-timestamp"]
        assert abs(int(stamp) - time.time()) < 300
        signatures = self.headers["webhook-signature"].split()
        signers = [n for n, key in consumer_keys.items()
                   if signature(key, message_id, stamp, body) in signatures]
        assert signers
        payload = json.loads(body)
        control = payload.get("type")
        if control:
            assert message_id.startswith(f"msg_{control}_")
        if control == "verification" and reject_challenge:
            return self.respond({"challenge": "wrong"})
        status = 503 if blocked and control != "verification" else 200
        if permanent_first and payload.get("eventId") == "first":
            status = 410
        record["attempts"].append({
            "id": message_id, "subscription": self.headers["X-MCP-Subscription-Id"],
            "signers": signers, "body": payload, "status": status,
        })
        self.respond({"challenge": payload["challenge"]} if control == "verification" else {}, status)


tls = ThreadingHTTPServer((address, 0), Handler)
tls.socket = tls_context(directory).wrap_socket(tls.socket, server_side=True)
trusted = ssl.create_default_context(cafile=directory / "ca.pem")
origin = f"https://{address}:{tls.server_port}"
threading.Thread(target=tls.serve_forever, daemon=True).start()
plain = ThreadingHTTPServer((address, 0), Handler)
print(json.dumps({"origin": origin, "http": f"http://{address}:{plain.server_port}"}), flush=True)
plain.serve_forever()
