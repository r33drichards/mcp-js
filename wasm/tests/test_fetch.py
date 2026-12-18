"""Exercise the optional WASIX fetch adapter against a local HTTP origin."""

import json
import unittest

from http_fixture import fixture
from smoke import HAS_NETWORK, call, network, run_payload


@unittest.skipUnless(HAS_NETWORK, "Requires the network-enabled WASIX build")
class FetchTest(unittest.TestCase):
    def setUp(self):
        self.origin = self.enterContext(fixture())

    def execute(self, *scripts, **env):
        prefix = f"const origin = {json.dumps(self.origin)};\n"
        data = "".join(call(i, code=prefix + code) + "\n" for i, code in enumerate(scripts))
        result = network(data, MCP_JS_FETCH=self.origin, **env)
        return [run_payload(json.loads(line)) for line in result.splitlines()]

    def test_json_headers_and_status(self):
        success, missing = self.execute("""
            const url = new URL('/json', origin);
            const res = await fetch(url);
            const copy = res.clone();
            console.log(res instanceof Response, res.ok, res.status, res.type, res.url === url.href,
                        res.headers.get('X-Fixture'), (await res.json()).answer, res.bodyUsed,
                        copy.url === res.url, (await copy.json()).answer);
        """, """
            const res = await fetch(origin + '/missing');
            console.log(res.ok, res.status, await res.text());
        """)
        self.assertEqual(success, {"output": "true true 200 basic true yes 42 true true 42"})
        self.assertEqual(missing, {"output": "false 404 not found"})

    def test_request_bodies(self):
        text, binary, streamed = self.execute("""
            const req = new Request(origin + '/echo', {
                method: 'POST',
                headers: new Headers({'X-Echo': 'hello', 'Content-Type': 'application/json'}),
                body: JSON.stringify({word: 'café'}),
            });
            const res = await fetch(req);
            console.log(req.bodyUsed, res.headers.get('x-method'), res.headers.get('x-echo'),
                        res.headers.get('content-type'), (await res.json()).word);
        """, """
            const bytes = await (await fetch(origin + '/bytes')).bytes();
            const res = await fetch(origin + '/echo', {method: 'PUT', body: bytes.subarray(1)});
            console.log(bytes.join(','), res.headers.get('x-method'), (await res.bytes()).join(','));
        """, """
            const body = ReadableStream.from(['hel', 'lo']).pipeThrough(new TextEncoderStream());
            console.log(await (await fetch(origin + '/echo', {method: 'POST', body})).text());
        """)
        self.assertEqual(text, {"output": "true POST hello application/json café"})
        self.assertEqual(binary, {"output": "0,1,127,128,255 PUT 1,127,128,255"})
        self.assertEqual(streamed, {"output": "hello"})

    def test_null_body(self):
        result, = self.execute("""
            const head = await fetch(origin + '/json', {method: 'HEAD'});
            const empty = await fetch(origin + '/empty');
            console.log(head.status, head.body === null, empty.status, empty.body === null);
        """)
        self.assertEqual(result, {"output": "200 true 204 true"})

    def test_redirects_never_followed(self):
        rejected, manual = self.execute(
            "await fetch(origin + '/redirect')",
            """
            const res = await fetch(origin + '/redirect', {redirect: 'manual'});
            console.log(res.status, res.redirected, res.headers.get('location'));
            """,
        )
        self.assertIn("Redirect", rejected["error"])
        self.assertEqual(manual, {"output": "302 false /json"})

    def test_abort_before_dispatch_and_during_upload(self):
        result, = self.execute("""
            try { await fetch(origin + '/json', {signal: AbortSignal.abort()}); }
            catch (error) { console.log(error.name); }
            const controller = new AbortController();
            const pending = fetch(origin + '/echo', {
                method: 'POST', body: new ReadableStream(), signal: controller.signal,
            });
            controller.abort(new Error('stopped'));
            try { await pending; } catch (error) { console.log(error.message); }
        """)
        self.assertEqual(result, {"output": "AbortError\nstopped"})

    def test_body_limits(self):
        upload, download = self.execute("""
            const body = ReadableStream.from([new Uint8Array(256 * 1024), new Uint8Array(1)]);
            await fetch(origin + '/echo', {method: 'POST', body});
        """, "await fetch(origin + '/large')")
        self.assertIn("256 KiB", upload["error"])
        self.assertIn("1 MiB", download["error"])

    def test_origin_and_policy(self):
        with fixture() as other:
            denied, = self.execute(f"await fetch({json.dumps(other + '/json')})")
        self.assertIn("denied", denied["error"])
        forbidden, = self.execute("""
            await fetch(origin + '/json', {headers: {Host: 'localhost'}});
        """)
        self.assertIn("header", forbidden["error"].lower())
        policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability != "fetch" }
            allow if {
                input.capability == "fetch"
                input.url_parsed.host == "127.0.0.1"
                input.method == "GET"
            }
        """
        allowed, denied = self.execute(
            "console.log((await fetch(origin + '/json')).status)",
            "await fetch(origin + '/echo', {method:'POST', body:'blocked'})",
            MCP_JS_POLICY=policy,
        )
        self.assertEqual(allowed, {"output": "200"})
        self.assertIn("denied", denied["error"])


if __name__ == "__main__":
    unittest.main()
