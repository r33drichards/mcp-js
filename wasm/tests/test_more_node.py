"""Exercise the additional Node modules on both compiled Wasm profiles."""

import json
import unittest

from smoke import HAS_NETWORK, MODULE, NETWORK_MODULE, call, run_module, run_payload


class NodeModulesTest(unittest.TestCase):
    def check_script(self, code, expected, **settings):
        for module in ([MODULE, NETWORK_MODULE] if HAS_NETWORK else [MODULE]):
            with self.subTest(module=module.name):
                raw = run_module(call(1, code=code) + "\n", module=module, **settings)
                self.assertEqual(run_payload(json.loads(raw)), {"output": expected})

    def test_platform_paths_and_builtin_registry(self):
        self.check_script(r"""
            import os from 'node:os';
            import { platform } from 'node:process';
            import { join } from 'node:path/posix';
            import win32 from 'node:path/win32';
            import { builtinModules, isBuiltin } from 'node:module';
            console.log(os.platform() === platform, os.arch(), os.endianness());
            console.log(join('/data', 'a', '..', 'b'), win32.join('C:\\', 'a', 'b'));
            console.log(builtinModules.includes('module'), isBuiltin('path/posix'),
                isBuiltin('node:crypto'), isBuiltin('node:child_process'),
                isBuiltin('custom'), typeof globalThis.require);
        """, "true wasm32 LE\n/data/b C:\\a\\b\ntrue true true false false undefined",
            MCP_JS_MODULES='{"custom":"export default 42"}')

    def test_string_decoder(self):
        self.check_script("""
            import { StringDecoder } from 'node:string_decoder';
            import { Buffer } from 'node:buffer';
            for (const encoding of ['utf8', 'utf-16le', 'base64', 'base64url', 'hex']) {
                const decoder = new StringDecoder(encoding);
                const view = Buffer.from('x💚y', encoding === 'utf-16le' ? encoding : 'utf8');
                const start = (view.length - 4) / 2;
                const prefix = decoder.write(new DataView(view.buffer, view.byteOffset + start, 2));
                view.fill(0, start, start + 2);
                console.log(prefix + decoder.end(view.subarray(start + 2, start + 4)));
            }
            const decoder = new StringDecoder();
            console.log(decoder.end(new Uint8Array([0xe2])), decoder.end(new Uint8Array([65])));
        """,
            "💚\n💚\n8J+Smg==\n8J-Smg\nf09f929a\n� A")

    def test_stream_consumers(self):
        self.check_script("""
            import { text, json, buffer, blob } from 'node:stream/consumers';
            import { Readable } from 'node:stream';
            import { Buffer } from 'node:buffer';
            const value = Buffer.from('café');
            const source = new Readable({ read() {
                this.push(value.subarray(0, 4)); this.push(value.subarray(4)); this.push(null);
            } });
            console.log(await text(source));
            console.log((await json(ReadableStream.from(['{"n":', '42}']))).n);
            console.log((await buffer([new Uint8Array([0,255])])).toString('hex'),
                (await blob(['💚'])).size);
        """, "café\n42\n00ff 4")

    def test_node_crypto(self):
        self.check_script("""
            import { createHash, createHmac, randomBytes, randomUUID, timingSafeEqual }
                from 'node:crypto';
            console.log(createHash('sha256').update('a').update('bc').digest('hex'));
            console.log(createHmac('sha256', 'key').update('abc').digest('hex'));
            const bytes = randomBytes(16);
            console.log(bytes.length, timingSafeEqual(bytes, bytes), randomUUID().length);
        """, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n"
             "9c196e32dc0175f86f4b1cb89289d6619de6bee699e4c378e68309ed97a1a6ab\n"
             "16 true 36")

    def test_builtin_metadata_preserves_module_policy(self):
        policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability != "module" }
            allow if { input.specifier in {"node:module", "node:crypto"} }
        """
        self.check_script("""
            import { isBuiltin } from 'node:module';
            console.log(isBuiltin('node:buffer'));
            try { await import('node:crypto'); } catch (e) {
                console.log(String(e).includes('node:buffer'), String(e).includes('denied'));
            }
        """, "true\ntrue true", MCP_JS_POLICY=policy)

    def test_crypto_random_values_follow_the_entropy_policy(self):
        policy = """
            package mcp.wasi
            default allow := false
            allow if { input.capability != "entropy" }
            allow if { input.operation == "getRandomValues"; input.out_length <= 8 }
        """
        self.check_script("""
            import { randomBytes, randomUUID } from 'node:crypto';
            console.log(randomBytes(8).length);
            for (const draw of [() => randomBytes(9), () => randomUUID()]) {
                try { draw(); } catch (e) { console.log(String(e).includes('denied')); }
            }
        """, "8\ntrue\ntrue", MCP_JS_POLICY=policy)


if __name__ == "__main__":
    unittest.main()
