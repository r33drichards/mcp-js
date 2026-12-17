"""Policy admission and synchronous HTTP behavior on the actual WASI command."""

import json
import unittest
from pathlib import Path

from smoke import call, cgi, payload, run_module

EXAMPLE = Path(__file__).resolve().parents[1] / "example.rego"
REST = "/api/exec"


class PolicyAndRestTest(unittest.TestCase):
    def test_example_policy(self):
        messages = [
            call(1, code="""
                import assert from 'node:assert';
                import {Buffer} from 'node:buffer';
                assert.strictEqual(Buffer.from('ok').length, 2);
                artifact('ok', 'text/plain', 'allowed');
                console.log('done');
            """),
            call(2, code="import 'node:querystring'"),
            call(3, code="console.log('not executed')" + " " * 16384),
        ]
        results = run_module(
            "\n".join(messages) + "\n", MCP_JS_POLICY=EXAMPLE.read_text()
        )
        ok, denied, oversized = map(json.loads, results.splitlines())
        self.assertEqual(payload(ok)["output"], "done")
        self.assertEqual(ok["result"]["content"][1]["text"], "allowed")
        self.assertIn("denied", payload(denied)["error"].lower())
        self.assertEqual(oversized["error"]["code"], -32003)

    def test_fail_closed(self):
        for policy in ("# no rule", "invalid policy", "package mcp.wasi\nallow := 1"):
            with self.subTest(policy=policy):
                reply = run_module(call(1, code="console.log(42)") + "\n", MCP_JS_POLICY=policy)
                self.assertIn(json.loads(reply)["error"]["code"], [-32603, -32003])
                status, _ = cgi('{"code":"console.log(42)"}', path=REST, MCP_JS_POLICY=policy)
                self.assertIn(status, [403, 503])

    def test_rest_exec(self):
        code = "const n: number = await Promise.resolve(21); console.log(2*n)"
        status, body = cgi(json.dumps({"code": code}), path=REST)
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(body), {"output": "42"})
        status, body = cgi(json.dumps({"code": "throw new Error('oops')"}), path=REST)
        self.assertEqual(status, 200)
        self.assertIn("oops", json.loads(body)["error"])

    def test_rest_request_checks(self):
        data = '{"code":"console.log(42)"}'
        self.assertEqual(cgi(path=REST)[0], 405)
        self.assertEqual(cgi(data, path=REST, token=None)[0], 503)
        self.assertEqual(cgi(data, path=REST, bearer=None)[0], 401)
        self.assertEqual(cgi(data, path=REST, HTTP_ORIGIN="https://example.org")[0], 403)
        self.assertEqual(cgi(data, path=REST, CONTENT_TYPE="text/plain")[0], 415)
        self.assertEqual(cgi(" " * (256 * 1024 + 1), path=REST)[0], 413)
        for invalid in ("{", '{"file":"a"}', '{"code":"", "claims":{}}'):
            self.assertEqual(cgi(invalid, path=REST)[0], 400)
