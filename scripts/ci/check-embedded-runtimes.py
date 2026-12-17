"""Check both engines through the same generated server.py bindings."""

import asyncio
import json
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread

import server


TOKEN = "fixture-downstream-token"
SEARCH = {
    "name": "search",
    "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]},
}


class Peer(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.headers.get_all("Authorization"), req))
        if self.headers.get("Authorization") != f"Bearer {TOKEN}":
            return self.send_error(401)
        if req["method"] == "notifications/initialized":
            self.send_response(202)
            self.end_headers()
            return
        # V8 negotiates discovery. QuickJS uses the initialize handshake.
        result = {
            "server/discover": {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}},
                                "resultType": "complete", "ttlMs": 0, "cacheScope": "private"},
            "initialize": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                           "serverInfo": {"name": "fixture", "version": "1"}},
            "tools/list": {"tools": [SEARCH], "resultType": "complete", "ttlMs": 0, "cacheScope": "private"},
            "tools/call": {"content": [{"type": "text", "text": "42"}], "resultType": "complete"},
        }[req["method"]]
        body = json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


TOOLS = """
    input.operation == "mcp_call_tool"
    input.server == "east"
    input.tool == "search"
    input.arguments.q in {"guest", "direct"}
"""
PROXY = """
    input.surface == "mcp"
    input.caller.transport == "embedded"
    input.server == "east"
    input.method in {"tools/list", "tools/call"}
"""
GUEST = """
    const answer = await mcp.callTool("east", "search", {q: "guest"})
    console.log(answer.content[0].text)
    try {
        await mcp.callTool("east", "search", {q: "forbidden"})
    } catch {
        console.log("denied")
    }
"""


class EmbeddedTest(unittest.TestCase):
    def setUp(self):
        self.peer = ThreadingHTTPServer(("127.0.0.1", 0), Peer)
        self.peer.requests = []
        worker = Thread(target=self.peer.serve_forever, args=(0.05,), daemon=True)
        worker.start()
        self.addCleanup(self.peer.server_close)
        self.addCleanup(worker.join)
        self.addCleanup(self.peer.shutdown)
        self.sources = json.dumps([{"name": "east", "transport": "http", "bearer_token": TOKEN,
                                    "url": f"http://127.0.0.1:{self.peer.server_port}/mcp"}])

    def check_runtime(self, runtime):
        catalog = {tool.name: tool for tool in runtime.list_tools()}
        self.assertNotIn(TOKEN, repr(catalog))
        self.assertEqual(json.loads(catalog["east__search"].input_schema_json), SEARCH["inputSchema"])
        with self.assertRaises(server.EmbeddedError):
            runtime.call_tool("east__search", '{"q":"forbidden"}')
        direct = runtime.call_tool("east__search", '{"q":"direct"}')
        self.assertEqual(json.loads(direct)["content"][0]["text"], "42")
        guest = asyncio.run(runtime.call_tool_async("run_js", json.dumps({"code": GUEST})))
        result = json.loads(json.loads(guest)["content"][0]["text"])
        self.assertNotIn(TOKEN, direct + guest)
        self.assertEqual(result.get("output"), "42\ndenied", result)
        calls = []
        for auth, req in self.peer.requests:
            self.assertEqual(auth, [f"Bearer {TOKEN}"])
            if req["method"] == "tools/call":
                calls.append((req["params"]["name"], req["params"]["arguments"]["q"]))
        self.assertEqual(calls, [("search", "direct"), ("search", "guest")])

    def test_quickjs(self):
        policy = f"""
            package mcp.wasi
            default allow := false
            allow if {{ input.capability == "run_js" }}
            allow if {{ input.capability == "mcp_tools"; {TOOLS} }}
            allow if {{ input.capability == "mcp_proxy"; {PROXY} }}
        """
        config = server.QuickJsConfig(policy=policy, servers=self.sources)
        self.check_runtime(server.EmbeddedRuntime.quickjs(config))

    def test_v8(self):
        def rego(category, rule):
            return {"policies": [{"url": f"inline:rego:package mcp.{category}\nimport rego.v1\n"
                                         f"default allow := false\nallow if {{ {rule} }}"}]}

        grant = {"pre": [{"url": "inline:js:function pre() { return {allow:true} }"}]}
        grants = {"service": grant, "runtime": grant, "console": grant,
                  "mcp_tools": rego("tools", TOOLS), "mcp_proxy": rego("proxy", PROXY)}
        limits = server.ExecutionLimitsBuilder().heap_memory_max_mb(64).execution_timeout_secs(5).build()
        config = server.EngineConfigBuilder().limits(limits).policies_json(json.dumps(grants)).build()
        engine = server.Engine.create_with_mcp(config, self.sources)
        try:
            self.check_runtime(server.EmbeddedRuntime.v8(engine))
        finally:
            closed = engine.close()
        self.assertEqual(closed.closed_mcp_connections, 1)


if __name__ == "__main__":
    unittest.main()
