"""In-memory ESM and Web APIs in the Wasmer build."""

import json
import unittest

from smoke import call, run_payload, run_module


def execute(code, **environment):
    reply = run_module(call(1, code=code) + "\n", **environment)
    return run_payload(json.loads(reply))


class ModulesTest(unittest.TestCase):
    def test_node_shims(self):
        result = execute("""
            import assert from 'node:assert/strict';
            import { Buffer } from 'node:buffer';
            import { EventEmitter } from 'node:events';
            import path from 'node:path';
            import { env } from 'node:process';
            import { parse } from 'node:querystring';
            import { setTimeout as delay } from 'node:timers/promises';
            import { format } from 'node:util';
            assert.equal(Object.keys(env).length, 0);
            assert.equal(typeof process, 'undefined');
            assert.equal(path.resolve('x', '../y'), '/y');
            assert.deepEqual(parse('key=one&key=two').key, ['one', 'two']);
            const events = new EventEmitter();
            events.once('value', value => console.log(format('%s!', value)));
            events.emit('value', await delay(1, Buffer.from('café').toString('base64')));
            events.emit('value', 'unexpected');
        """, MCP_JS_TOKEN="host-only")
        self.assertEqual(result, {"output": "Y2Fmw6k=!"})

    def test_custom_esm(self):
        modules = {
            "math": "export const twice = x => x * 2;",
            "app": "import { twice } from 'math'; export default twice(21);",
        }
        result = execute("""
            import answer from 'app';
            const { twice } = await import('math');
            console.log(answer, twice(answer));
        """, MCP_JS_MODULES=json.dumps(modules))
        self.assertEqual(result, {"output": "42 84"})

    def test_no_implicit_loaders(self):
        for name in ["node:child_process", "file:///app.js", "https://example.org/app.js", "./math"]:
            with self.subTest(name=name):
                result = execute(f"import '{name}';", MCP_JS_MODULES='{"math":"export default 42;"}')
                self.assertIn("Not a bundled module", result["error"])

    def test_reserved_modules(self):
        for bad_config in ['{"node:buffer":"export default 1;"}', '{"a":123}', "invalid"]:
            result = execute("console.log(123)", MCP_JS_MODULES=bad_config)
            self.assertIn("MCP_JS_MODULES", result["error"])
            self.assertEqual(result["output"], "")

    def test_policy_checks_dependencies(self):
        policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability != "module" }
            allow if { input.specifier == "app" }
        """
        modules = {"app": "import 'node:buffer';"}
        result = execute("import 'app';", MCP_JS_MODULES=json.dumps(modules), MCP_JS_POLICY=policy)
        self.assertIn("node:buffer", result["error"])
        self.assertIn("denied by policy", result["error"])

    def test_encoding(self):
        result = execute(r"""
            import assert from 'node:assert';
            const text = new TextEncoder().encode('💚');
            const decoder = new TextDecoder('utf8', { fatal: true });
            assert.equal(decoder.decode(text.subarray(0, 2), { stream: true }), '');
            assert.equal(decoder.decode(text.subarray(2)), '💚');
            assert.throws(() => decoder.decode(new Uint8Array([255])), TypeError);
            assert.equal(decoder.decode(text), '💚');
            assert.equal(new TextDecoder('windows-1252').decode(new Uint8Array([128])), '€');
            assert.equal(atob(' Y Q \n== '), 'a');
            assert.throws(() => atob('!'), DOMException);
            assert.throws(() => btoa('💚'), DOMException);
            console.log(atob(btoa('café')));
        """)
        self.assertEqual(result, {"output": "café"})

    def test_web_apis(self):
        result = execute("""
            import { URL } from 'node:url';
            import { ReadableStream } from 'node:stream/web';
            const url = new URL('../path', 'https://example.org/sub/');
            url.searchParams.append('k', 'two words');
            url.hash = 'ok';
            const body = ReadableStream.from(['hel', 'lo']).pipeThrough(new TextEncoderStream());
            const response = new Response(body);
            console.log(url.href, await response.text(), typeof fetch, typeof Deno);
        """)
        self.assertEqual(result, {
            "output": "https://example.org/path?k=two+words#ok hello undefined undefined"
        })


if __name__ == "__main__":
    unittest.main()
