"""WASIX ESM and HTTPS integration, using only ephemeral loopback services."""

import json
from pathlib import Path
import ssl
import subprocess
import tempfile
import unittest

from http_fixture import fixture
from smoke import HAS_NETWORK, call, network, run_payload, run_module


def execute(*scripts, **env):
    data = "".join(call(i, code=code) + "\n" for i, code in enumerate(scripts))
    return [run_payload(json.loads(line)) for line in network(data, **env).splitlines()]


def local_certificates(directory):
    # Use a temporary CA to test TLS with the production certificate verifier.
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=directory, capture_output=True, check=True)

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-keyout", "ca.key", "-out", "ca.pem", "-subj", "/CN=Test CA",
            "-addext", "basicConstraints=critical,CA:TRUE")
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", "key.pem",
            "-out", "request.csr", "-subj", "/CN=localhost")
    (directory / "ext.cnf").write_text("subjectAltName=IP:127.0.0.1\n")
    openssl("x509", "-req", "-in", "request.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-out", "server.pem", "-extfile", "ext.cnf", "-days", "1")
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(directory / "server.pem", directory / "key.pem")
    return tls, (directory / "ca.pem").read_text()


@unittest.skipUnless(HAS_NETWORK, "Requires the network-enabled WASIX build")
class RemoteTest(unittest.TestCase):
    def test_static_dynamic_and_typescript(self):
        with fixture() as origin:
            static, dynamic = execute(
                f'import n from "{origin}/module.js"; console.log(n, typeof fetch)',
                f'console.log((await import("{origin}/module.ts")).default)',
                MCP_JS_IMPORTS=origin,
            )
            self.assertEqual(static, {"output": "42 undefined"})
            self.assertEqual(dynamic, {"output": "42"})

    def test_fetch_asset_relative_to_module(self):
        with fixture() as origin:
            url = f"{origin}/lib/asset.js?v=1#asset"
            result, = execute(
                f'import asset, {{ url }} from "{url}";'
                'console.log(url, (await (await fetch(asset)).json()).answer)',
                MCP_JS_IMPORTS=origin, MCP_JS_FETCH=origin,
            )
            self.assertEqual(result, {"output": f"{url} 42"})

    def test_origin_and_dependency_policy(self):
        with fixture() as origin:
            script = f'import n from "{origin}/module.js"; console.log(n)'
            denied, = execute(script, MCP_JS_FETCH=origin)
            self.assertIn("denied", denied["error"])
            policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability == "run_js" }
            allow if { input.capability == "module"; input.url_parsed.path == "/module.js" }
            """
            denied, = execute(script, MCP_JS_IMPORTS=origin, MCP_JS_POLICY=policy)
            self.assertIn("nested.js", denied["error"])
            self.assertIn("denied", denied["error"])
            for wrong in (origin + "/module.js", "*", "file:///data"):
                bad, = execute(script, MCP_JS_IMPORTS=wrong)
                self.assertIn("MCP_JS_IMPORTS", bad["error"])

    def test_registry_mapping_before_download(self):
        policy = """
        package mcp.wasi
        default allow := true
        allow := false if {
            input.capability == "module"
            input.url in {"https://esm.sh/lodash-es@4.17.21", "https://esm.sh/jsr/@std/path@1.0.0"}
        }
        """
        for specifier in ["npm:lodash-es@4.17.21", "jsr:@std/path@1.0.0"]:
            result, = execute(f'import "{specifier}"', MCP_JS_IMPORTS="https://esm.sh",
                              MCP_JS_POLICY=policy)
            self.assertIn("denied by policy", result["error"])

    def test_rejected_modules(self):
        with fixture() as origin:
            errors = execute(*[f'import "{origin}/{path}"' for path in
                               ["missing", "redirect", "invalid.js", "large"]],
                             MCP_JS_IMPORTS=origin)
            self.assertIn("404", errors[0]["error"])
            self.assertIn("302", errors[1]["error"])
            self.assertIn("invalid.js", errors[2]["error"])
            self.assertIn("1 MiB", errors[3]["error"])

    def test_no_shared_request_cap_and_chunked_body(self):
        with fixture() as origin:
            budget, chunked = execute(
                f'import "{origin}/nested.js";'
                f'for(let i=0;i<40;i++) await fetch("{origin}/json"); console.log("fetched");',
                f'console.log(await (await fetch("{origin}/chunked")).text())',
                MCP_JS_FETCH=origin, MCP_JS_IMPORTS=origin,
            )
            self.assertEqual(budget, {"output": "fetched"})
            self.assertEqual(chunked, {"output": "hello"})

    def test_portable_profile_ignores_network_settings(self):
        args = call(1, code="console.log(typeof fetch)") + "\n"
        origin = "https://example.org"
        for result in [network(args), run_module(args, MCP_JS_FETCH=origin)]:
            self.assertEqual(run_payload(json.loads(result)), {"output": "undefined"})

    def test_https(self):
        with tempfile.TemporaryDirectory() as tmp:
            tls, ca = local_certificates(Path(tmp))
            with fixture(tls) as origin:
                code = (f'import n from "{origin}/module.js";'
                        f'const r = await fetch("{origin}/json");'
                        'console.log(n, (await r.json()).answer)')
                config = {"MCP_JS_IMPORTS": origin, "MCP_JS_FETCH": origin}
                untrusted, = execute(code, **config)
                self.assertIn("error", untrusted)
                trusted, = execute(code, MCP_JS_CA_CERT=ca, **config)
                self.assertEqual(trusted, {"output": "42 42"})
