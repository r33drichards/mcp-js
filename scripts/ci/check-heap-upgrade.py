"""Exercise an on-disk heap across two separately loaded embedded runtimes."""

import json
import sys
from pathlib import Path

import server


def main():
    directory, mode, operation = sys.argv[1:]
    path = Path(directory)
    grant = {"pre": [{"url": "inline:js:function pre() { return {allow:true} }"}]}
    config = (
        server.EngineConfigBuilder()
        .limits(server.ExecutionLimitsBuilder().heap_memory_max_mb(64).execution_timeout_secs(10).build())
        .policies_json(json.dumps(dict.fromkeys(("console", "runtime", "service"), grant)))
        .data_dir(directory)
        .heap_store(server.BlobStoreBuilder().backend(server.StoreBackend.DIRECTORY).build())
        .build()
    )
    engine = server.Engine.create(config)
    try:
        assert engine.v8_sandbox_enabled() == (mode == "sandbox")
        args = {"wait": True, "code": "globalThis.counter = new Uint16Array([41])"}
        if operation != "save":
            args["heap"] = (path / "original-id").read_text()
            args["code"] = "console.log(++counter[0])"
            original = path / "heaps" / args["heap"]
            before = original.read_bytes()
        result = json.loads(engine.call_tool("run_js", json.dumps(args), None, None))
        if operation == "save":
            assert result.get("heap"), result
            (path / "original-id").write_text(result["heap"])
        elif operation == "reject":
            error = result.get("error") or ""
            assert "incompatible" in error and not result.get("heap"), result
            assert ("legacy-v8" if mode == "sandbox" else "V8 Sandbox") in error, result
            assert original.read_bytes() == before
        else:
            assert operation == "resume" and result["heap"] and result["heap"] != args["heap"], result
            assert result["output"].strip() == "42", result
    finally:
        engine.close()


if __name__ == "__main__":
    main()
