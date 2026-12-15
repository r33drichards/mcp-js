"""Exercise JavaScript through the actual native UniFFI Python library."""
from __future__ import annotations

import argparse
import ctypes
import json
from pathlib import Path

import server as mcp_v8


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--require-v8-sandbox", action="store_true")
    args = parser.parse_args()
    limits = (
        mcp_v8.ExecutionLimitsBuilder()
        .heap_memory_max_mb(64)
        .execution_timeout_secs(2)
        .build()
    )
    policies = {
        "console": {"pre": [{"url": "inline:js:function pre(i) { return {allow:i.level===0} }"}]}
    }
    config = mcp_v8.EngineConfigBuilder().limits(limits).policies_json(json.dumps(policies))
    engine = mcp_v8.Engine.create(config.build())

    def run(code: str) -> dict:
        return json.loads(engine.call_tool("run_js", json.dumps({"code": code}), None, None))

    try:
        assert "denied" in run('console.error("private")')["error"]
        assert "42" in run("console.log(6 * 7)")["output"]
        if args.require_v8_sandbox:
            # Resolve the symbol on the exact library already initialized by UniFFI.
            library = Path(mcp_v8.__file__).with_name("libmcp_v8_uniffi.so")
            enabled = ctypes.CDLL(str(library)).mcp_js_v8_sandbox_enabled
            enabled.argtypes = ()
            enabled.restype = ctypes.c_bool
            if not enabled():
                raise RuntimeError("The linked V8 Sandbox is inactive")
            refused = run("new ArrayBuffer(64 * 1024 * 1024 + 1)")
            error = refused.get("error", "")
            assert "RangeError" in error or "Out of memory: V8 heap limit exceeded" in error, refused
            refused = run("const arr = new Array(1e9).fill(0); arr.length")
            assert "RangeError" in refused.get("error", ""), refused
            assert run("console.log(new Array(1e9).fill(9, 3, 5)[4])")["output"].strip() == "9"
            assert "42" in run("console.log(new Uint16Array([42])[0])")["output"]
        assert "awaited" in run('console.log(await Promise.resolve("awaited"))')["output"]
        assert "probe-error" in run('throw new Error("probe-error")')["error"]
        assert run("while (true) {} ").get("error"), "nonterminating JS must time out"
        assert "recovered" in run('console.log("recovered")')["output"]
        assert not engine.close().already_shutdown
        assert engine.close().already_shutdown
        try:
            run("console.log(1)")
        except mcp_v8.RuntimeError:
            pass
        else:
            raise AssertionError("execution after shutdown succeeded")
    finally:
        engine.close()

    for memory, timeout in ((0, 2), (64, 0), (4097, 2), (64, 301)):
        try:
            mcp_v8.Engine.create_stateless(memory, timeout)
        except mcp_v8.RuntimeError:
            pass
        else:
            raise AssertionError("invalid limits accepted")
    print("Python native JavaScript execution passed: output, await, errors, timeout recovery, shutdown")


if __name__ == "__main__":
    main()
