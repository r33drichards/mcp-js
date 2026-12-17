"""URLPattern and Web Crypto on the compiled WASI and WASIX commands."""

import hashlib
import hmac
import json
import unittest

from smoke import HAS_NETWORK, MODULE, NETWORK_MODULE, call, run_module, run_payload


class MoreWebTest(unittest.TestCase):
    def check(self, code, expected, **env):
        for module in (MODULE, NETWORK_MODULE) if HAS_NETWORK else (MODULE,):
            with self.subTest(module=module):
                reply = run_module(call(1, code=code) + "\n", module=module, **env)
                self.assertEqual(run_payload(json.loads(reply)), {"output": expected})

    def test_url_pattern(self):
        self.check("""
            const p = new URLPattern({hostname: ':tenant.example.org', pathname: '/shop/:sku'},
                                     {ignoreCase: true});
            const result = p.exec('https://Tea.example.org/SHOP/42');
            console.log(result.hostname.groups.tenant, result.pathname.groups.sku);
            console.log(p.test({hostname: 'tea.example.org', pathname: '/shop/17'}),
                        p.exec('https://example.org/shop/17') === null);
            const base = 'https://example.org/app/';
            const route = new URLPattern('book/:id', base);
            console.log(route.exec('book/27', base).pathname.groups.id);
            for (const run of [
                () => new URLPattern('relative-only'),
                () => new URLPattern({pathname: 'x'.repeat(8192)}),
                () => route.test('x'.repeat(8192), base)
            ]) {
                try { run(); } catch (e) { console.log(e.name); }
            }
        """, "tea 42\ntrue true\n27\nTypeError\nTypeError\nTypeError")

    def test_secure_random(self):
        self.check(r"""
            const buf = new Uint32Array(20);
            const middle = buf.subarray(1, -1);
            console.log(crypto.getRandomValues(middle) === middle,
                        middle.some(n => n !== 0), buf[0], buf.at(-1));
            const id = crypto.randomUUID();
            const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
            console.log(uuid.test(id), id !== crypto.randomUUID(), typeof Deno);
            for (const view of [new Uint8Array(0), new Uint8Array(65536),
                                new Uint32Array(16385), new Float64Array(1)]) {
                try { console.log(crypto.getRandomValues(view).byteLength); }
                catch (e) { console.log(e.name); }
            }
        """, "true true 0 0\ntrue true undefined\n0\n65536\nQuotaExceededError\nTypeMismatchError")

    def test_entropy_grants_are_per_operation_and_byte_length(self):
        policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability in {"run_js", "module"} }
            allow if {
                input.capability == "entropy"
                input.operation == "getRandomValues"
                input.out_length == 16
            }
        """
        self.check("""
            import { randomBytes } from 'node:crypto';
            console.log(crypto.getRandomValues(new Uint32Array(4)).length, randomBytes(16).length);
            try { crypto.getRandomValues(new Uint32Array(16)); } catch (e) { console.log(e.message); }
            try { crypto.randomUUID(); } catch (e) { console.log(e.message); }
            try { randomBytes(17); } catch (e) { console.log(e.message); }
            console.log((await crypto.subtle.digest('SHA-256', new Uint8Array())).byteLength);
        """, "4 16\n" + "Entropy denied by policy\n" * 3 + "32", MCP_JS_POLICY=policy)

    def test_digests_and_hmac(self):
        expected = []
        for name in ("sha1", "sha256", "sha384", "sha512"):
            expected.extend([hashlib.new(name, b"abc").hexdigest(),
                             hmac.digest(b"key", b"abc", name).hex(), "true false"])
        expected.extend(["InvalidAccessError", "InvalidAccessError", "NotSupportedError"])
        self.check("""
            const {subtle} = crypto;
            const encoder = new TextEncoder();
            const data = encoder.encode('_abc_').subarray(1, 4);
            const hex = buf => Array.from(new Uint8Array(buf), b => b.toString(16).padStart(2, '0')).join('');
            let signer, verifier, mac;
            for (const hash of ['SHA-1', 'SHA-256', 'SHA-384', 'SHA-512']) {
                console.log(hex(await subtle.digest({name: hash}, data)));
                const key = usage => subtle.importKey('raw', encoder.encode('key'),
                    {name: 'HMAC', hash}, false, [usage]);
                signer = await key('sign');
                verifier = await key('verify');
                mac = await subtle.sign('HMAC', signer, data);
                console.log(hex(mac));
                console.log(await subtle.verify({name: 'HMAC'}, verifier, mac, data),
                            await subtle.verify('HMAC', verifier, mac, data.subarray(1)));
            }
            for (const run of [
                () => subtle.sign('HMAC', verifier, data),
                () => subtle.verify('HMAC', signer, mac, data),
                () => subtle.digest('MD5', data)
            ]) {
                try { await run(); } catch (e) { console.log(e.name); }
            }
        """, "\n".join(expected))
