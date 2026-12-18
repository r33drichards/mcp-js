"""Check WASIX heap snapshots through the compiled MCP and HTTP endpoints."""

import json
import tempfile
import unittest

from smoke import HAS_NETWORK, NETWORK_MODULE, TOKEN, call, cgi, network, payload
from test_executions import stdio


@unittest.skipUnless(HAS_NETWORK, "Build the WASIX module first")
class HeapTest(unittest.TestCase):
    def test_restore_graph_and_branch_without_replaying_code(self):
        with stdio(module=NETWORK_MODULE) as send:
            first = payload(send("run_js", snapshot=True, code="""
                globalThis.cart = {units: 9007199254740993n, date: new Date(1234),
                                   bytes: new Uint8Array([7, 255])};
                cart.self = cart;
                globalThis.alias = cart;
                console.log("original");
            """))
            heap = first["heap"]
            self.assertRegex(heap, r"^[a-f0-9]{64}$")
            info = payload(send("get_execution", execution_id=first["execution_id"]))
            self.assertEqual(info["heap"], heap)
            branch = payload(send("run_js", heap=heap, code="""
                alias.units += 1n;
                console.log(cart.self === cart, cart === alias, String(cart.units),
                            cart.date.getTime(), cart.bytes instanceof Uint8Array, cart.bytes[1]);
            """))
            self.assertEqual(branch["output"], "true true 9007199254740994 1234 true 255")
            self.assertNotEqual(branch["heap"], heap)
            for source, expected in ((heap, "9007199254740993"),
                                     (branch["heap"], "9007199254740994")):
                run = payload(send("run_js", heap=source, code="console.log(String(cart.units))"))
                self.assertEqual(run["output"], expected)
            clean = payload(send("run_js", code="console.log(typeof cart)"))
            self.assertEqual(clean["output"], "undefined")
            self.assertNotIn("heap", clean)

    def test_restore_skips_init_and_runs_pre_run_on_restored_globals(self):
        with stdio(module=NETWORK_MODULE,
                   MCP_JS_INIT_SCRIPT="globalThis.n = 40; console.log('init')",
                   MCP_JS_PRE_RUN_SCRIPT="n += 1") as send:
            first = payload(send("run_js", snapshot=True, code="console.log(n)"))
            self.assertEqual(first["output"], "init\n41")
            next_run = payload(send("run_js", heap=first["heap"], code="console.log(n)"))
            self.assertEqual(next_run["output"], "42")

    def test_failed_or_unrepresentable_state_never_produces_a_heap(self):
        with stdio(module=NETWORK_MODULE) as send:
            for code in ("globalThis.n = 1; throw Error('stop')",
                         "globalThis.fn = () => 42",
                         "globalThis.big = 'x'.repeat(300000)"):
                with self.subTest(code=code):
                    run = payload(send("run_js", snapshot=True, code=code))
                    self.assertTrue(run["error"])
                    self.assertIsNone(run.get("heap"))
                    info = payload(send("get_execution", execution_id=run["execution_id"]))
                    self.assertEqual(info["status"], "failed")
                    self.assertIsNone(info["heap"])

    def test_requires_wasix_history_and_a_known_heap(self):
        for options in ({}, {"module": NETWORK_MODULE, "MCP_JS_EXECUTIONS": "off"}):
            with self.subTest(options=options), stdio(**options) as send:
                self.assertIn("error", send("run_js", snapshot=True, code="42"))
                self.assertIn("error", send("run_js", heap="0" * 64, code="42"))
        with stdio(module=NETWORK_MODULE) as send:
            self.assertEqual(send("run_js", heap="../file", code="42")["error"]["code"], -32602)
            self.assertEqual(send("run_js", heap="0" * 64, code="42")["error"]["code"], -32004)

    def test_volume_restore_checks_owner_and_current_policy(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        options = dict(module=NETWORK_MODULE, volumes=[f"{root}:/executions"],
                       MCP_JS_EXECUTIONS="volume")
        save = json.dumps({"code": "globalThis.n = 42", "snapshot": True})
        status, body = cgi(save, path="/api/exec", **options)
        self.assertEqual(status, 200, body)
        heap = json.loads(body)["heap"]
        restore = call(1, code="console.log(n)", heap=heap)
        other = TOKEN + "-other"
        _, body = cgi(restore, token=other, bearer=other, **options)
        self.assertEqual(json.loads(body)["error"]["code"], -32004)
        for missing, args in (("save_heap", call(1, code="42", snapshot=True)),
                              ("restore_heap", restore)):
            policy = f'package mcp.wasi\nallow if {{input.capability != "{missing}"}}'
            _, body = cgi(args, MCP_JS_POLICY=policy, **options)
            self.assertEqual(json.loads(body)["error"]["code"], -32003)
        _, body = cgi(restore, **options)
        self.assertEqual(payload(json.loads(body))["output"], "42")

    def test_worker_restores_and_commits_a_new_heap(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        options = dict(volumes=[f"{root}:/executions"], MCP_JS_EXECUTIONS="volume",
                       MCP_JS_JOBS="volume")
        with stdio(module=NETWORK_MODULE, **options) as send:
            first = payload(send("run_js", snapshot=True, code="globalThis.n = 41"))
            queued = payload(send("run_js", heap=first["heap"], wait=False, code="n += 1"))
            network("", "--", "--worker-once", **options)
            info = payload(send("get_execution", execution_id=queued["execution_id"]))
            self.assertEqual(info["status"], "completed", info)
            self.assertNotEqual(info["heap"], first["heap"])
            restored = payload(send("run_js", heap=info["heap"], code="console.log(n)"))
            self.assertEqual(restored["output"], "42")
