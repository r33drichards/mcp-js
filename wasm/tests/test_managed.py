"""Exercise guest and directly forwarded tools against a real HTTP MCP peer."""

import json
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread
import time
import unittest

from http_fixture import _Handler
from test_auth import JwtFixture, ISSUER
from smoke import HAS_NETWORK, STDIO_TOOLS, TOKEN, call, network, payload, request, run_module, run_payload


BEARER = "fixture-downstream-credential-12345678"
SESSION = "fixture-downstream-session"
VERSION = "2025-06-18"
SEARCH = {
    "name": "search",
    "description": "Find an answer",
    "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]},
}
BASE = """
package mcp.wasi
default allow := false
allow if { input.capability == "run_js" }
"""
GUEST = """
allow if { input.capability == "mcp_tools"; input.operation == "list_servers" }
allow if {
    input.capability == "mcp_tools"
    input.operation == "list_tools"
    input.server_name in {"east", ""}
}
"""
CALL = """
allow if {
    input.capability == "mcp_tools"
    input.operation == "mcp_call_tool"
    input.server == "east"
    input.tool == "search"
    input.arguments.q != "denied"
}
"""
PROXY = """
allow if {
    input.capability == "mcp_proxy"
    input.surface == "mcp"
    input.server == "east"
    input.method in {"tools/list", "tools/call"}
}
"""
POLICY = BASE + GUEST + CALL + PROXY
LIST = request(1, "tools/list", {})


def direct(q, name="east__search"):
    return request(2, "tools/call", {"name": name, "arguments": {"q": q},
                                     "_meta": {"private": "caller-only"}})


CLIENT_SECRET = "fixture-client-secret-12345678"


class _Peer(_Handler):
    def do_DELETE(self):
        self.server.closed.append(self.headers.get("Mcp-Session-Id"))
        self._reply(204)

    def do_GET(self):
        if self.path == "/realms/codex/.well-known/openid-configuration":
            base = f"http://127.0.0.1:{self.server.server_port}"
            return self._reply(200, json.dumps({
                "issuer": base + "/realms/codex",
                "token_endpoint": base + "/realms/codex/protocol/openid-connect/token",
            }).encode(), "application/json")
        return self._reply(404)

    def do_POST(self):
        if self.path == "/realms/codex/protocol/openid-connect/token":
            body = self.rfile.read(int(self.headers["Content-Length"]))
            self.server.oauth_requests.append((body.decode(), self.headers))
            if getattr(self.server, "oauth_fail", False):
                return self._reply(400, b'{"error":"invalid_client","detail":"private"}',
                                   "application/json")
            n = len(self.server.oauth_requests)
            return self._reply(200, json.dumps({
                "access_token": f"oauth-token-{n}", "token_type": "Bearer",
                "expires_in": getattr(self.server, "oauth_expires", 3600),
            }).encode(), "application/json")
        if self.path != "/mcp":
            return self._reply(404)
        msg = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((msg, self.headers))
        if self.headers.get("Authorization") == "Bearer expired":
            return self._reply(401, b"private authentication error")
        if (getattr(self.server, "oauth_reject_first", False)
                and self.headers.get("Authorization") == "Bearer oauth-token-1"):
            return self._reply(401, b"private authentication error")
        if (msg["method"] == "tools/call"
                and msg["params"]["arguments"].get("q") == "unauthorized"):
            return self._reply(401, b"private authentication error")
        respond = {
            "initialize": self.initialize,
            "notifications/initialized": lambda *_: self._reply(202),
            "tools/list": self.list_tools,
            "tools/call": self.call_tool,
        }
        reply = {"jsonrpc": "2.0", "id": msg.get("id")}
        respond[msg["method"]](msg.get("params", {}), reply)

    def respond_json(self, reply, headers=None):
        self._reply(200, json.dumps(reply).encode(), "application/json", headers)

    def initialize(self, params, reply):
        reply["result"] = {"protocolVersion": VERSION, "capabilities": {"tools": {}},
                           "serverInfo": {"name": "fixture", "version": "1"}}
        self.respond_json(reply, {"Mcp-Session-Id": SESSION})

    def list_tools(self, params, reply):
        reply["result"] = self.server.pages[params.get("cursor")]
        self.respond_json(reply)

    def call_tool(self, params, reply):
        q = params["arguments"]["q"]
        if q == "slow":
            time.sleep(2)
            self.close_connection = True
            return
        if q == "disconnect":
            self.close_connection = True
            return
        if q == "reject":
            reply["error"] = {"code": -32602, "message": "private error", "data": BEARER}
            return self.respond_json(reply)
        reply["result"] = {
            "content": [{"type": "text", "text": "failed" if q == "error" else "42"}],
            "structuredContent": {"answer": 42}, "isError": q == "error",
            "_meta": {"private": "peer-only"},
        }
        if q == "stream":
            del reply["result"]["isError"]
            stream = f": heartbeat\r\n\r\nevent: message\r\ndata: {json.dumps(reply)}\r\n\r\n"
            return self._reply(200, stream.encode(), "text/event-stream")
        self.respond_json(reply)


@unittest.skipUnless(HAS_NETWORK, "Requires the network-enabled WASIX build")
class ManagedTest(JwtFixture, unittest.TestCase):
    def setUp(self):
        self.peer = ThreadingHTTPServer(("127.0.0.1", 0), _Peer)
        self.addCleanup(self.peer.server_close)
        self.peer.requests = []
        self.peer.closed = []
        self.peer.oauth_requests = []
        self.peer.pages = {None: {"tools": [], "nextCursor": "second"}, "second": {"tools": [SEARCH]}}
        thread = Thread(target=self.peer.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(self.peer.shutdown)
        self.servers = json.dumps([{"name": "east", "transport": "http", "bearer_token": BEARER,
                                    "url": f"http://127.0.0.1:{self.peer.server_port}/mcp"}])

    def send(self, *messages, policy=POLICY, runner=network):
        env = {"MCP_JS_SERVERS": self.servers}
        if policy is not None:
            env["MCP_JS_POLICY"] = policy
        raw = runner("\n".join(messages) + "\n", **env)
        self.assertNotIn(BEARER, raw)
        self.assertNotIn(SESSION, raw)
        self.assertNotIn(CLIENT_SECRET, raw)
        self.assertNotIn("oauth-token-", raw)
        return [json.loads(line) for line in raw.splitlines()]

    def calls(self):
        return [msg["params"] for msg, _ in self.peer.requests if msg["method"] == "tools/call"]

    def test_guest_discovery_and_finite_sse(self):
        reply, = self.send(call(1, code="""
            const [name] = mcp.servers;
            const [tool] = mcp.listTools(name);
            const result = await mcp.callTool(tool.server, tool.name, {q: "stream"});
            console.log(JSON.stringify([name, tool, result.structuredContent.answer,
                                        mcp.listTools().length, typeof fetch, result.isError]));
        """), policy=BASE + GUEST + CALL)
        self.assertEqual(json.loads(payload(reply)["output"]),
                         ["east", {"server": "east", **SEARCH}, 42, 1, "undefined", False])
        self.assertEqual([msg["method"] for msg, _ in self.peer.requests], [
            "initialize", "notifications/initialized", "tools/list", "tools/list", "tools/call",
        ])
        self.assertEqual(self.peer.closed, [SESSION])
        for _, headers in self.peer.requests[1:]:
            self.assertEqual(headers["Mcp-Session-Id"], SESSION)
            self.assertEqual(headers["Mcp-Protocol-Version"], VERSION)
            self.assertIn("text/event-stream", headers["Accept"])
        self.assertNotIn("id", self.peer.requests[1][0])

    def test_tool_errors_keep_their_mcp_semantics(self):
        guest, forwarded = self.send(call(1, code="""
            try { await mcp.callTool("east", "search", {q: "error"}) }
            catch (e) { console.log(e instanceof McpToolError, e.serverName, e.toolName,
                                    e.result.isError, e.result.content[0].text) }
        """), direct("error"))
        self.assertEqual(run_payload(guest), {"output": "true east search true failed"})
        self.assertTrue(forwarded["result"]["isError"])
        self.assertEqual(forwarded["result"]["content"][0]["text"], "failed")

    def test_direct_call_keeps_the_two_http_legs_separate(self):
        data = direct("hello")
        raw = network(data, "--", "--cgi", REQUEST_METHOD="POST", PATH_INFO="/mcp",
                      CONTENT_TYPE="application/json", CONTENT_LENGTH=str(len(data)),
                      MCP_JS_TOKEN=TOKEN, HTTP_AUTHORIZATION="Bearer " + TOKEN,
                      HTTP_MCP_SESSION_ID="caller-session", HTTP_X_PRIVATE="caller-only",
                      MCP_JS_SERVERS=self.servers, MCP_JS_POLICY=BASE + CALL + PROXY)
        self.assertNotIn(BEARER, raw)
        self.assertNotIn("peer-only", raw)
        reply = json.loads(raw.split("\n\n", 1)[1])
        self.assertEqual(reply["id"], 2)
        self.assertEqual(reply["result"]["structuredContent"], {"answer": 42})
        self.assertEqual(reply["result"]["content"], [{"type": "text", "text": "42"}])
        self.assertEqual(self.calls(), [{"name": "search", "arguments": {"q": "hello"}}])
        for msg, headers in self.peer.requests:
            self.assertEqual(headers.get_all("Authorization"), ["Bearer " + BEARER])
            self.assertNotIn("caller-only", str(headers) + str(msg))
            self.assertNotIn("caller-session", str(headers))

    def test_filtered_catalog_and_call_validation(self):
        duplicate = dict(SEARCH, name="duplicate")
        self.peer.pages[None]["tools"] = [
            duplicate, dict(SEARCH, name="private", _meta={"ui": {"visibility": ["app"]}}),
            dict(SEARCH, name="bad", inputSchema={"type": "string"}),
        ]
        self.peer.pages["second"]["tools"].append(duplicate)
        policy = BASE + PROXY + 'allow if { input.capability == "mcp_tools" }'
        listing, *invalid = self.send(
            LIST, direct(123), *(direct("hello", f"east__{n}") for n in
                                ("private", "duplicate", "bad", "unknown")), policy=policy)
        tools = listing["result"]["tools"]
        self.assertEqual([t["name"] for t in tools], [*STDIO_TOOLS, "east__search"])
        self.assertEqual(tools[-1]["inputSchema"], SEARCH["inputSchema"])
        for reply in invalid:
            self.assertIn("error", reply)
        self.assertFalse(self.calls())

    def test_policy_checks_are_independent(self):
        guest = call(1, code='await mcp.callTool("east", "search", {q: "denied"})')
        for policy in (None, BASE + PROXY, POLICY):
            with self.subTest(policy=policy):
                js, proxy = self.send(guest, direct("denied"), policy=policy)
                self.assertTrue("error" in js or "error" in payload(js))
                self.assertIn("error", proxy)
        listing, proxy = self.send(LIST, direct("hello"), policy=BASE + GUEST + CALL)
        self.assertEqual([t["name"] for t in listing["result"]["tools"]], STDIO_TOOLS)
        self.assertIn("error", proxy)
        self.assertFalse(self.calls())

    def test_no_retry_or_protocol_error_leak(self):
        failed, rejected = self.send(direct("disconnect"), direct("reject"))
        self.assertIn("Outcome unknown", failed["error"]["message"])
        self.assertEqual(rejected["error"]["code"], -32602)
        self.assertNotIn("private error", str(rejected))
        self.assertEqual([p["arguments"]["q"] for p in self.calls()], ["disconnect", "reject"])

    def test_bundled_example_and_repeated_calls(self):
        policy = (Path(__file__).resolve().parents[1] / "managed.rego").read_text()
        self.peer.pages[None]["tools"] = [dict(SEARCH, name="other")]
        listing, proxy, guest = self.send(LIST, direct("test"), call(3, code="""
            for (let i = 0; i < 2; ++i) {
                const reply = await mcp.callTool("east", "search", {q: String(i)});
                console.log(reply.content[0].text);
            }
        """), policy=policy)
        self.assertEqual([t["name"] for t in listing["result"]["tools"]], [*STDIO_TOOLS, "east__search"])
        self.assertEqual(proxy["result"]["structuredContent"], {"answer": 42})
        self.assertEqual(run_payload(guest), {"output": "42\n42"})
        self.assertEqual(len(self.calls()), 3)
        self.assertEqual(self.peer.closed, [SESSION] * 3)

    def test_verified_identity_and_per_tool_policy(self):
        policy = BASE + CALL + """
        allow if {
            input.capability == "mcp_proxy"
            input.method == "tools/call"
            input.name == "search"
            input.arguments.q == "hello"
            input.caller.transport == "http"
            input.caller.issuer == "%s"
            input.caller.subject == "approved"
        }
        """ % ISSUER
        for sub in ["approved", "other"]:
            data = direct("hello")
            raw = network(data, "--", "--cgi", REQUEST_METHOD="POST", PATH_INFO="/mcp",
                          CONTENT_TYPE="application/json", CONTENT_LENGTH=str(len(data)),
                          HTTP_AUTHORIZATION="Bearer " + self.sign(sub=sub),
                          MCP_JS_SERVERS=self.servers, MCP_JS_POLICY=policy, **self.config)
            reply = json.loads(raw.split("\n\n", 1)[1])
            self.assertEqual("result" in reply, sub == "approved")
        self.assertEqual(len(self.calls()), 1)

    def test_no_continuation_or_implicit_replay(self):
        msg = json.loads(direct("hello"))
        msg["params"]["requestState"] = "old interaction"
        reply, = self.send(json.dumps(msg))
        self.assertEqual(reply["error"]["code"], -32602)
        self.assertFalse(self.peer.requests)

    def test_each_server_uses_its_own_credential_and_session(self):
        east, = json.loads(self.servers)
        self.servers = json.dumps([east, dict(east, name="west", bearer_token="west-token")])
        policy = BASE + 'allow if { input.capability in {"mcp_tools", "mcp_proxy"} }'
        guest, = self.send(call(1, code="""
            const tools = mcp.listTools();
            for (const {server, name} of tools) {
                const r = await mcp.callTool(server, name, {q: "hello"});
                console.log(server, r.content[0].text);
            }
        """), policy=policy)
        self.assertEqual(run_payload(guest), {"output": "east 42\nwest 42"})
        auth = [headers["Authorization"] for msg, headers in self.peer.requests
                if msg["method"] == "tools/call"]
        self.assertEqual(auth, ["Bearer " + BEARER, "Bearer west-token"])
        self.assertEqual(self.peer.closed, [SESSION, SESSION])

    def test_expired_downstream_token(self):
        server, = json.loads(self.servers)
        self.servers = json.dumps([dict(server, bearer_token="expired")])
        listing, reply = self.send(LIST, direct("hello"))
        self.assertEqual([t["name"] for t in listing["result"]["tools"]], STDIO_TOOLS)
        self.assertIn("401", reply["error"]["message"])
        self.assertNotIn("private authentication error", str(reply))
        self.assertFalse(self.calls())

    def test_malformed_settings_fail_before_connecting(self):
        server, = json.loads(self.servers)
        for invalid in ([server, server], [dict(server, name="east__west")],
                        [dict(server, transport="stdio")], [dict(server, url="file:///tmp")],
                        [dict(server, bearer_token="not\na token")]):
            self.servers = json.dumps(invalid)
            reply, = self.send(direct("hello"))
            self.assertIn("error", reply)
        self.assertFalse(self.peer.requests)

    def test_structured_output_and_catalog_failures(self):
        self.peer.pages["second"]["tools"] = [dict(SEARCH, outputSchema={
            "type": "object", "properties": {"answer": {"type": "string"}}})]
        bad, = self.send(direct("hello"))
        self.assertIn("error", bad)
        self.peer.pages["second"]["nextCursor"] = "second"
        listing, bad = self.send(LIST, direct("hello"))
        self.assertEqual([t["name"] for t in listing["result"]["tools"]], STDIO_TOOLS)
        self.assertIn("error", bad)
        self.assertEqual(len(self.calls()), 1)

    def test_managed_request_obeys_guest_deadline(self):
        slow, after = self.send(
            call(1, code='await mcp.callTool("east","search",{q:"slow"})', execution_timeout_secs=1),
            call(2, code="console.log(42)"))
        self.assertIn("error", payload(slow))
        self.assertEqual(run_payload(after), {"output": "42"})
        self.assertEqual(len(self.calls()), 1)

    def oauth_servers(self, **oauth):
        base = f"http://127.0.0.1:{self.peer.server_port}"
        config = {"issuer": base + "/realms/codex", "client_id": "mcp-js-service",
                  "client_secret": CLIENT_SECRET, **oauth}
        return json.dumps([{"name": "east", "transport": "http", "oauth": config,
                            "url": base + "/mcp"}])

    def test_oauth_client_credentials_cached_per_invocation(self):
        self.servers = self.oauth_servers(scope="openid", resource="weechat-mcp")
        guest, = self.send(call(1, code="""
            for (let i = 0; i < 2; ++i) {
                const r = await mcp.callTool("east", "search", {q: String(i)});
                console.log(r.content[0].text);
            }
        """), policy=BASE + GUEST + CALL)
        self.assertEqual(run_payload(guest), {"output": "42\n42"})
        self.assertEqual(len(self.peer.oauth_requests), 1)
        form, headers = self.peer.oauth_requests[0]
        self.assertIn("grant_type=client_credentials", form)
        self.assertIn("scope=openid", form)
        self.assertIn("resource=weechat-mcp", form)
        import base64
        self.assertEqual(headers["Authorization"], "Basic " + base64.b64encode(
            f"mcp-js-service:{CLIENT_SECRET}".encode()).decode())
        for _, req_headers in self.peer.requests:
            self.assertEqual(req_headers.get_all("Authorization"),
                             ["Bearer oauth-token-1"])

    def test_oauth_401_refreshes_before_dispatch_only(self):
        self.peer.oauth_reject_first = True
        self.servers = self.oauth_servers()
        reply, = self.send(direct("hello"))
        self.assertEqual(reply["result"]["structuredContent"], {"answer": 42})
        self.assertEqual(len(self.peer.oauth_requests), 2)
        self.assertEqual(len(self.calls()), 1)

    def test_oauth_tool_call_401_is_never_replayed(self):
        self.servers = self.oauth_servers()
        reply, = self.send(direct("unauthorized"))
        self.assertIn("401", reply["error"]["message"])
        self.assertEqual(len(self.calls()), 1)
        self.assertEqual(len(self.peer.oauth_requests), 1)

    def test_oauth_failures_fail_closed_without_leaking_secret(self):
        self.peer.oauth_fail = True
        self.servers = self.oauth_servers()
        listing, reply = self.send(LIST, direct("hello"))
        self.assertEqual([t["name"] for t in listing["result"]["tools"]], STDIO_TOOLS)
        self.assertIn("OAuth", reply["error"]["message"])
        self.assertNotIn("invalid_client", str(reply))
        self.assertFalse(self.calls())

    def test_oauth_and_bearer_are_mutually_exclusive(self):
        server, = json.loads(self.oauth_servers())
        self.servers = json.dumps([dict(server, bearer_token=BEARER)])
        reply, = self.send(direct("hello"))
        self.assertIn("error", reply)
        self.assertFalse(self.peer.requests)
        self.assertFalse(self.peer.oauth_requests)

    def test_oauth_short_lived_token_is_refetched(self):
        self.peer.oauth_expires = 1
        self.servers = self.oauth_servers()
        reply, = self.send(direct("hello"))
        self.assertEqual(reply["result"]["structuredContent"], {"answer": 42})
        self.assertGreater(len(self.peer.oauth_requests), 1)

    def test_portable_ignores_managed_servers(self):
        guest, listing, proxy = self.send(call(1, code="console.log(typeof mcp)"),
                                          LIST, direct("hello"), runner=run_module)
        self.assertEqual(run_payload(guest), {"output": "undefined"})
        self.assertEqual([t["name"] for t in listing["result"]["tools"]], STDIO_TOOLS)
        self.assertIn("error", proxy)
        self.assertFalse(self.peer.requests)
