"""Operator scripts execute as ordered modules in each fresh QuickJS context."""

import json
import unittest

from smoke import HAS_NETWORK, MODULE, NETWORK_MODULE, call, cgi, payload, run_module
from test_executions import stdio


def run(code, **env):
    return payload(json.loads(run_module(call(1, code=code) + "\n", **env)))


class InitScriptsTest(unittest.TestCase):
    def test_stages_share_globals_but_keep_private_bindings_and_reset_each_run(self):
        hooks = {
            "MCP_JS_INIT_SCRIPT": """
                import {setTimeout as delay} from 'node:timers/promises';
                const secret: number = 20;
                globalThis.seed = (globalThis.seed ?? 0) + await delay(1, secret);
                console.log('init', seed);
            """,
            "MCP_JS_PRE_RUN_SCRIPT": """
                const extra: number = 2;
                globalThis.answer = seed * 2 + extra;
                console.log('pre', typeof secret);
            """,
            "MCP_JS_MODULES": json.dumps({"dep": "export default globalThis.answer;"}),
        }
        code = "import value from 'dep'; console.log(value, typeof extra); globalThis.seed = 1;"
        for module in (MODULE, NETWORK_MODULE) if HAS_NETWORK else (MODULE,):
            with self.subTest(module=module), stdio(module=module, **hooks) as send:
                for _ in range(2):
                    result = payload(send("run_js", code=code))
                    self.assertNotIn("error", result)
                    self.assertEqual(result["output"], "init 20\npre undefined\n42 undefined")
                    page = payload(send("get_execution_output", execution_id=result["execution_id"]))
                    self.assertEqual(page["data"], result["output"])

    def test_rest_single_hook_and_artifact(self):
        script = "globalThis.x = 'ok'; artifact('stage', 'text/plain', x)"
        for setting in ("MCP_JS_INIT_SCRIPT", "MCP_JS_PRE_RUN_SCRIPT"):
            with self.subTest(setting=setting):
                status, body = cgi(json.dumps({"code": "console.log(x)"}), path="/api/exec",
                                   **{setting: script})
                self.assertEqual(status, 200)
                result = json.loads(body)
                self.assertEqual(result["output"], "ok")
                self.assertEqual(result["artifacts"][0]["data"], "ok")

    def test_failure_stops_later_modules(self):
        for setting, prefix, source in (
            ("MCP_JS_INIT_SCRIPT", "init", "throw new Error('boom')"),
            ("MCP_JS_PRE_RUN_SCRIPT", "pre-run", "await Promise.reject(new Error('boom'))"),
            ("MCP_JS_INIT_SCRIPT", "init", "Promise.reject(new Error('boom'))"),
        ):
            with self.subTest(setting=setting, source=source):
                hooks = {"MCP_JS_PRE_RUN_SCRIPT": "console.log('later')",
                         setting: "console.log('before'); " + source}
                result = run("import 'dep'; console.log('guest')",
                             MCP_JS_MODULES='{"dep":"console.log(123)"}', **hooks)
                self.assertEqual(result["output"], "before")
                self.assertIn(prefix + " script failed:", result["error"])

    def test_operator_modules_obey_the_guest_policy(self):
        result = run("console.log('guest')", MCP_JS_INIT_SCRIPT="import 'node:util';",
                     MCP_JS_POLICY='package mcp.wasi\nallow if {input.capability == "run_js"}')
        self.assertEqual(result["output"], "")
        self.assertIn("init script failed:", result["error"])
        self.assertIn("denied by policy", result["error"])

    def test_no_file_loading_or_custom_module_shadowing(self):
        result = run("console.log('guest')", MCP_JS_PRE_RUN_SCRIPT="@/data/bootstrap.js")
        self.assertIn("requires inline source", result["error"])
        self.assertEqual(result["output"], "")
        for name in ("init.js", "pre_run.js"):
            with self.subTest(name=name):
                result = run("console.log('guest')", MCP_JS_MODULES=json.dumps({name: "export {};"}))
                self.assertIn("reserved module", result["error"])
                self.assertEqual(result["output"], "")

    def test_deadline_spans_all_stages(self):
        delay = "await new Promise(resolve => setTimeout(resolve, 650));"
        with stdio(MCP_JS_INIT_SCRIPT=delay, MCP_JS_PRE_RUN_SCRIPT=delay) as send:
            result = payload(send("run_js", code="console.log('guest')", execution_timeout_secs=1))
            self.assertEqual(result["output"], "")
            self.assertIn("timed out", result["error"])
            info = payload(send("get_execution", execution_id=result["execution_id"]))
            self.assertEqual(info["status"], "timed_out")

    def test_shared_console_limit_stops_guest(self):
        log = "console.log('x'.repeat(132000));"
        result = run("console.log('guest')", MCP_JS_INIT_SCRIPT=log, MCP_JS_PRE_RUN_SCRIPT=log)
        self.assertIn("pre-run script failed: Console output exceeded", result["error"])
        self.assertEqual(result["output"], "x" * 132000)
