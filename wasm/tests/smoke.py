"""Exercise the built WASI module with Wasmer. Run with python3 wasm/tests/smoke.py."""

import json
import os
import subprocess
import unittest
from email.parser import BytesParser
from pathlib import Path
from uuid import UUID


MODULE = Path(__file__).resolve().parents[1] / "target/wasm32-wasip1/release/mcp-js.wasm"
NETWORK_MODULE = MODULE.with_name("mcp-js-wasix.wasm")
HAS_NETWORK = NETWORK_MODULE.is_file()
SHARED_SCRIPT = Path(__file__).resolve().parents[2] / "server/tests/fixtures/stateless-run.ts"
TOKEN = "dummy-token-for-local-smoke-tests-only"
HISTORY_TOOLS = ["get_execution", "get_execution_output", "list_executions"]
ARTIFACT_TOOLS = ["get_artifact", "list_artifacts"]
STDIO_TOOLS = ["run_js", *HISTORY_TOOLS, *ARTIFACT_TOOLS]


def network(data, *args, **env):
    return run_module(data, *args, module=NETWORK_MODULE, **env)


def module_command(*args, volumes=(), module=MODULE, **env):
    command = [os.environ.get("WASMER", "wasmer"), "run"]
    if module == NETWORK_MODULE:
        command.append("--net")
    for volume in volumes:
        command.extend(["--volume", str(volume)])
    for key, value in env.items():
        command.extend(["--env", f"{key}={value}"])
    return [*command, module, *args]


def run_module(data, *args, **env):
    return subprocess.check_output(
        module_command(*args, **env), input=data, encoding="utf-8", timeout=120
    )


def request(request_id, method, params):
    message = {"jsonrpc": "2.0", "method": method, "params": params}
    if request_id is not None:
        message["id"] = request_id
    return json.dumps(message)


def call(request_id, **arguments):
    return request(request_id, "tools/call", {"name": "run_js", "arguments": arguments})


def payload(reply):
    return json.loads(reply["result"]["content"][0]["text"])


def run_payload(reply):
    """Validate the stdio run ID before comparing the inline result."""
    result = payload(reply)
    value = result.pop("execution_id")
    if str(UUID(value, version=4)) != value:
        raise AssertionError(f"Expected canonical UUIDv4, got {value!r}")
    return result


def cgi_bytes(data="", *, path="/mcp", token=TOKEN, bearer=TOKEN, **headers):
    """Preserve binary response bytes, including any CRLF inside the payload."""
    env = {
        "REQUEST_METHOD": "POST" if data else "GET",
        "PATH_INFO": path,
        "CONTENT_LENGTH": str(len(data.encode())),
        **headers,
    }
    if data:
        env.setdefault("CONTENT_TYPE", "application/json")
    if bearer is not None:
        env["HTTP_AUTHORIZATION"] = f"Bearer {bearer}"
    if token is not None:
        env["MCP_JS_TOKEN"] = token
    response = subprocess.check_output(
        module_command("--", "--cgi", **env), input=data.encode(), timeout=120
    )
    raw, body = response.split(b"\r\n\r\n", 1)
    headers = BytesParser().parsebytes(raw)
    return int(headers.get("Status", "200 OK").split()[0]), headers, body


def cgi(data="", **options):
    status, _, body = cgi_bytes(data, **options)
    return status, body.decode()


class SmokeTest(unittest.TestCase):
    def test_stdio(self):
        init = {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "smoke", "version": "1"},
        }
        messages = [
            request(1, "initialize", init),
            request(None, "notifications/initialized", {}),
            request(2, "tools/list", {}),
            call(3, code=SHARED_SCRIPT.read_text(encoding="utf-8")),
            call(4, code="""console.log(typeof saved, typeof Deno, typeof process,
                typeof require, typeof fetch, typeof fs)"""),
            call(5, code="console.log('before'); throw new Error('boom')"),
            call(6, code=42),
            call(7, file="disabled.js"),
            "{",
            call(8, code="while (true) {}", execution_timeout_secs=1),
            call("newline", code=r"console.log('keep\n')"),
            call("after", code="console.log(7)"),
        ]
        lines = run_module("\n".join(messages) + "\n").splitlines()
        replies = {r["id"]: r for r in map(json.loads, lines)}
        self.assertEqual(len(lines), 11)  # No reply to notifications/initialized.
        self.assertEqual(replies[1]["result"]["protocolVersion"], init["protocolVersion"])
        self.assertIn("QuickJS", replies[1]["result"]["instructions"])
        self.assertIn("tools", replies[1]["result"]["capabilities"])
        self.assertEqual([t["name"] for t in replies[2]["result"]["tools"]], STDIO_TOOLS)
        self.assertEqual(run_payload(replies[3]), {"output": "answer 42\n[INFO] done"})
        self.assertEqual(payload(replies[4])["output"].split(), ["undefined"] * 6)
        self.assertEqual(payload(replies[5])["output"], "before")
        self.assertIn("boom", payload(replies[5])["error"])
        for reply in (replies[6], replies[7]):
            if "error" in reply:
                self.assertEqual(reply["error"]["code"], -32602)
            else:
                self.assertTrue(payload(reply)["error"])
        self.assertEqual(replies[None]["error"]["code"], -32700)
        self.assertRegex(payload(replies[8])["error"].lower(), r"time(d )?out")
        self.assertEqual(payload(replies["newline"])["output"], "keep\n")
        self.assertEqual(payload(replies["after"])["output"], "7")

    def test_limits_and_recovery(self):
        messages = [
            "x" * (256 * 1024 + 1),
            call(1, code="console.log('x'.repeat(300000))"),
            call(2, code="new Uint8Array(24 * 1024 * 1024)", heap_memory_max_mb=16),
            call(3, code="while (true) {}", execution_timeout_secs=0),
            call(4, code="console.log(structuredClone([1, 2]))"),
        ]
        lines = run_module("\n".join(messages) + "\n").splitlines()
        oversized, output, memory, timeout, good = map(json.loads, lines)
        self.assertEqual(oversized["error"]["code"], -32600)
        self.assertIn("256 KiB", payload(output)["error"])
        self.assertIn("out of memory", payload(memory)["error"])
        self.assertIn("execution_timeout_secs", payload(timeout)["error"])
        self.assertEqual(payload(good)["output"], "[ 1, 2 ]")

    def test_cgi(self):
        data = call(1, code="console.log(6 * 7)")
        self.assertEqual(cgi(path="/health", token=None, bearer=None)[0], 200)
        self.assertEqual(cgi(data, token=None)[0], 503)
        self.assertEqual(cgi(data, bearer=None)[0], 401)
        self.assertEqual(cgi(data, bearer="wrong")[0], 401)
        self.assertEqual(cgi(data, HTTP_ORIGIN="https://example.org")[0], 403)
        self.assertEqual(cgi(data, HTTP_MCP_PROTOCOL_VERSION="invalid")[0], 400)
        self.assertEqual(cgi(data, CONTENT_TYPE="text/plain")[0], 415)
        self.assertEqual(cgi(data, path="/other")[0], 404)
        self.assertEqual(cgi(path="/mcp")[0], 405)
        status, body = cgi(data, HTTP_MCP_PROTOCOL_VERSION="2025-06-18")
        self.assertEqual(status, 200)
        self.assertEqual(payload(json.loads(body))["output"], "42")
        self.assertEqual(cgi(request(None, "notifications/initialized", {})), (202, ""))


if __name__ == "__main__":
    unittest.main()
