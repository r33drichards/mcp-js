"""Each inline response contains only the artifacts written during that call."""

import json
import unittest

from smoke import call, cgi, payload, run_module, run_payload


class ArtifactTest(unittest.TestCase):
    def test_mcp_content_and_isolation(self):
        code = """
            artifact('table', 'text/csv', 'old');
            const bytes = new Uint8Array([255, 65, 66, 255]);
            artifact('chart', 'image/png', bytes.subarray(1, 3));
            artifact('sound', 'audio/wav', bytes.buffer);
            artifact('file', 'application/octet-stream', new DataView(bytes.buffer, 0, 2));
            bytes.fill(0);
            artifact('table', 'text/csv', 'café');
        """
        messages = [call(1, code=code), call(2, code="console.log('ok')")]
        first, second = map(json.loads, run_module("\n".join(messages) + "\n").splitlines())
        meta = payload(first)["artifacts"]
        self.assertEqual([m["key"] for m in meta], ["chart", "sound", "file", "table"])
        self.assertEqual([m["size_bytes"] for m in meta], [2, 4, 2, 5])
        self.assertEqual([m["encoding"] for m in meta], ["base64"] * 3 + ["utf-8"])
        self.assertTrue(all(m["inline"] and "data" not in m for m in meta))
        _, image, audio, binary, text = first["result"]["content"]
        self.assertEqual(image, {"type": "image", "mimeType": "image/png", "data": "QUI="})
        self.assertEqual(audio, {"type": "audio", "mimeType": "audio/wav", "data": "/0FC/w=="})
        self.assertEqual(binary, {"type": "text", "text": "/0E="})
        self.assertEqual(text, {"type": "text", "text": "café"})
        self.assertEqual(run_payload(second), {"output": "ok"})
        self.assertEqual(len(second["result"]["content"]), 1)

    def test_rest_and_policy(self):
        script = json.dumps({"code": "artifact('out', 'text/plain', 'héllo')"})
        status, body = cgi(script, path="/api/exec")
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(body)["artifacts"], [{
            "key": "out", "mime_type": "text/plain", "size_bytes": 6,
            "inline": True, "encoding": "utf-8", "data": "héllo"
        }])
        policy = """
        package mcp.wasi
        default allow := false
        allow if { input.capability != "artifact" }
        allow if { input.key == "out"; input.data_length < 6 }
        """
        status, body = cgi(script, path="/api/exec", MCP_JS_POLICY=policy)
        self.assertEqual(status, 200)
        result = json.loads(body)
        self.assertIn("denied", result["error"])
        self.assertNotIn("artifacts", result)
        allowed = json.dumps({"code": "artifact('out', 'text/plain', 'hello')"})
        status, body = cgi(allowed, path="/api/exec", MCP_JS_POLICY=policy)
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(body)["artifacts"][0]["data"], "hello")

    def test_limits_and_failed_replacement(self):
        messages = [
            call(1, code="""
                artifact('a', 'text/plain', 'kept');
                artifact('b', 'text/plain', 'also kept');
                artifact('a', 'text/plain', new Uint8Array(256 * 1024));
            """),
            call(2, code="for (let i=0; i<17; ++i) artifact(String(i), 'text/plain', '');"),
            call(3, code="artifact('', 'text/plain', 'bad')"),
            call(4, code="artifact('key', 'invalid', 'bad')"),
            call(5, code="artifact('key', 'text/plain', 42)"),
        ]
        replies = list(map(json.loads, run_module("\n".join(messages) + "\n").splitlines()))
        self.assertIn("256 KiB", payload(replies[0])["error"])
        self.assertEqual([b["text"] for b in replies[0]["result"]["content"][1:]],
                         ["kept", "also kept"])
        self.assertIn("16 artifacts", payload(replies[1])["error"])
        self.assertEqual(len(payload(replies[1])["artifacts"]), 16)
        for reply in replies[2:]:
            self.assertIn("artifact", payload(reply)["error"])
            self.assertNotIn("artifacts", payload(reply))


if __name__ == "__main__":
    unittest.main()
