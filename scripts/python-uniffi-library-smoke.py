"""Exercise JavaScript through the actual native UniFFI Python library."""
from __future__ import annotations

import argparse
import asyncio
import ctypes
import json
from pathlib import Path

import sys

if "--package" in sys.argv:
    from mcp_js import _bindings as mcp_v8
else:
    import server as mcp_v8


async def check_callback(engine):
    definition = mcp_v8.ToolDefinition(name="echo", description="Echo", input_schema_json='{"type":"object"}')
    channel = mcp_v8.HostToolRun.create("host", [definition])
    code = 'console.log((await mcp.callTool("host", "echo", {value: 42})).content[0].text)'
    request = (mcp_v8.ToolCallRequestBuilder().name("run_js")
               .arguments_json(json.dumps({"code": code, "wait": True}))
               .host_tools(channel).build())

    async def respond():
        call = await channel.next_call()
        assert call and call.name == "echo"
        assert channel.respond(call.id, json.dumps(json.loads(call.arguments_json)["value"]), False)

    try:
        raw, _ = await asyncio.wait_for(asyncio.gather(engine.invoke_tool(request), respond()), 15)
        result = json.loads(raw)
        assert result["status"] == "completed" and result["output"].strip() == "42", result
    finally:
        channel.close()


def check_heap(limits):
    grant = {"pre": [{"url": "inline:js:function pre() { return {allow:true} }"}]}
    config = (mcp_v8.EngineConfigBuilder().limits(limits)
              .policies_json(json.dumps(dict.fromkeys(("console", "runtime", "service"), grant)))
              .heap_store(mcp_v8.BlobStoreBuilder().backend(mcp_v8.StoreBackend.DIRECTORY).build())
              .build())
    engine = mcp_v8.Engine.create(config)

    def run(code, **options):
        args = json.dumps({"code": code, "wait": True, **options})
        return json.loads(engine.call_tool("run_js", args, None, None))

    try:
        saved = run("globalThis.data = new Uint16Array([42, 65535]);"
                    "globalThis.grow = new ArrayBuffer(1, {maxByteLength: 16777216});")
        assert saved.get("heap"), saved
        rejected = run("data[0] = 0", heap=saved["heap"], heap_memory_max_mb=16)
        assert "budget" in (rejected.get("error") or ""), rejected
        restored = run("console.log(data.join())", heap=saved["heap"])
        assert restored["output"].strip() == "42,65535", restored
    finally:
        engine.close()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--package", action="store_true")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--require-v8-sandbox", action="store_true")
    mode.add_argument("--legacy-v8", action="store_true")
    args = parser.parse_args()
    limits = (
        mcp_v8.ExecutionLimitsBuilder()
        .heap_memory_max_mb(64)
        .execution_timeout_secs(2)
        .build()
    )
    policies = {
        "console": {"pre": [{"url": "inline:js:function pre(i) { return {allow:i.level===0} }"}]},
        "mcp_tools": {"pre": [{"url": "inline:js:function pre() { return {allow:true} }"}]},
    }
    config = mcp_v8.EngineConfigBuilder().limits(limits).policies_json(json.dumps(policies))
    engine = mcp_v8.Engine.create(config.build())

    def run(code: str) -> dict:
        return json.loads(engine.call_tool("run_js", json.dumps({"code": code}), None, None))

    try:
        assert "denied" in run('console.error("private")')["error"]
        assert "42" in run("console.log(6 * 7)")["output"]
        assert engine.v8_sandbox_enabled() == (not args.legacy_v8)
        if not args.legacy_v8:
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
            asyncio.run(check_callback(engine))
            check_heap(limits)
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
