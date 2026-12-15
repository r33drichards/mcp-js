import subprocess
import unittest
from unittest.mock import patch


class EngineTests(unittest.TestCase):
    def test_sandbox_handles_sparse_fill_and_keeps_running(self):
        from mcp_js import Engine, EngineError

        with Engine() as engine:
            self.assertTrue(engine.v8_sandbox_enabled())
            result = engine.run_js("const arr = new Array(1e9).fill(0); arr.length")
            self.assertIn("RangeError", result.error or "")
            partial = engine.run_js(
                "const a = new Array(1e9).fill(42, 3, 5);"
                "if (a[3] !== 42 || a[4] !== 42 || 2 in a || 5 in a) throw Error()"
            )
            self.assertTrue(partial.ok, partial.error)
            self.assertTrue(engine.run_js("if (6 * 7 !== 42) throw Error()").ok)
        with self.assertRaises(EngineError):
            engine.v8_sandbox_enabled()

    def test_permissions_are_opt_in(self):
        from mcp_js import Engine, EngineError

        observer = {"url": "inline:js:function pre() { return true }"}
        grant = {"url": "inline:js:function pre() { return {allow:true} }"}
        veto = {"url": "inline:js:function pre() { return false }"}
        for hooks in ([], [observer], [grant, veto], [veto, grant]):
            policies = {"console": {"pre": hooks}} if hooks else None
            with self.subTest(hooks=hooks), Engine(policies=policies) as engine:
                self.assertTrue(engine.run_js("if (6 * 7 !== 42) throw Error()").ok)
                result = engine.run_js("console.log(42)")
                self.assertIn("denied", result.error)
                self.assertEqual(result.output, "")
        with self.assertRaises(EngineError):
            Engine(policies={"console": {"pre": [{"url": "inline:js:invalid !"}]}})

    def test_execution_without_subprocesses(self):
        with patch.object(
            subprocess,
            "Popen",
            side_effect=AssertionError("runtime spawned a subprocess"),
        ):
            from mcp_js import Engine, EngineError

            grant = {"pre": [{"url": "inline:js:function pre() { return {allow:true} }"}]}
            policies = {"console": grant, "artifacts": grant}
            with Engine(timeout_secs=1, policies=policies) as engine:
                result = engine.run_js("console.log(6 * 7)")
                self.assertTrue(result.ok)
                self.assertIn("42", result.output)
                self.assertIn(
                    "awaited",
                    engine.run_js(
                        'console.log(await Promise.resolve("awaited"))'
                    ).output,
                )
                self.assertIn("probe", engine.run_js('throw new Error("probe")').error)
                self.assertFalse(engine.run_js("while (true) {}").ok)
                self.assertIn(
                    "recovered", engine.run_js('console.log("recovered")').output
                )
                result = engine.run_js('artifact("test", "text/plain", "hello")')
                self.assertEqual(result.artifacts[0]["key"], "test")
            engine.close()
            with self.assertRaises(EngineError):
                engine.run_js("1")
            with self.assertRaises(EngineError), engine:
                pass

    def test_bad_arguments(self):
        from mcp_js import Engine

        for kwargs in ({"memory_mb": True}, {"timeout_secs": 1.5}, {"policies": []}):
            with self.assertRaises(TypeError):
                Engine(**kwargs)
        for kwargs in ({"memory_mb": 0}, {"timeout_secs": 301}):
            with self.assertRaises(ValueError):
                Engine(**kwargs)
        with Engine() as engine, self.assertRaises(TypeError):
            engine.run_js(None)

    def test_context_closes_after_exception(self):
        from mcp_js import Engine, EngineError

        with self.assertRaisesRegex(ValueError, "caller"), Engine() as engine:
            raise ValueError("caller")
        with self.assertRaises(EngineError):
            engine.run_js("1")


if __name__ == "__main__":
    unittest.main()
