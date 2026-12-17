"""Build explicit grants for CI servers bound to loopback."""

import json
import os
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[3]


def policies(suite, mode=None):
    config = {}
    if suite in ("cli", "chartjs", "tools", "python", "single", "cluster", "sqlite-wasm"):
        config["console"] = {
            "pre": [{"url": "inline:js:function pre(i) { return {allow: i.level === 0} }"}]
        }
    if suite in ("single", "cluster"):
        # Use normal server defaults unless benchmarking the additional
        # operator policy. Both runs exercise identical guest grants.
        if mode == "stateful":
            config["runtime"] = {"pre": [{"url": (
                "inline:js:function pre(i) { return {allow: i.operation === 'saveHeap'} }"
            )}]}
        if os.environ.get("LOADTEST_SERVICE_POLICY", "0") == "0":
            return json.dumps(config)
    service = (ROOT / "policies/service.rego").read_text()
    if suite == "sqlite-wasm":
        path = json.dumps(os.environ["SQLITE_WASM_PATH"])
        config["wasm"] = {"pre": [{"url": (
            "inline:js:function pre(i) { return {allow: i.operation === 'load' "
            "&& i.name === 'sqlite' && i.path === " + path + "} }"
        )}]}
    if suite in ("tools", "python"):
        service += """
allow if {
    input.caller == "service"
    input.operation == "mcp.connect"
    input.metadata.transport == "stdio"
    input.metadata.server == "UPSTREAM"
}
allow if {
    input.caller == "service"
    input.operation in {"mcp.discover", "mcp.send", "mcp.receive", "mcp.call"}
    input.metadata.server == "UPSTREAM"
}
""".replace("UPSTREAM", suite)
        config["mcp_tools"] = {
            "policies": [{"url": Path(__file__).resolve().with_name("mcp_e2e.rego").as_uri()}]
        }
    if suite == "chartjs":
        directory = ROOT / "examples/chartjs/policies"
        config["modules"] = {"pre": [{"url": (
            "inline:js:function pre(i) { return {allow: i.url_parsed.scheme === 'https' "
            "&& i.url_parsed.host === 'esm.sh'} }"
        )}]}
        config["fetch"] = {"policies": [{"url": (directory / "fetch.rego").as_uri()}]}
        config["filesystem"] = {"policies": [{"url": (directory / "fs.rego").as_uri()}]}
    if suite == "cluster":
        service += """
allow if {
    input.caller == "service"
    input.operation in {
        "cluster_open", "cluster_read", "cluster_scan", "cluster_write",
        "cluster_flush", "cluster_entropy", "cluster_accept", "cluster_receive",
        "cluster_respond",
    }
}
allow if {
    input.caller == "service"
    input.operation == "cluster_bind"
    input.metadata.address in {"127.0.0.1:4001", "127.0.0.1:4002", "127.0.0.1:4003"}
}
allow if {
    input.caller == "service"
    input.operation == "cluster_rpc"
    input.metadata.peer in {"127.0.0.1:4001", "127.0.0.1:4002", "127.0.0.1:4003"}
}
"""
    config["service"] = {"policies": [{"url": "inline:rego:" + service}]}
    return json.dumps(config)


if __name__ == "__main__":
    print(policies(*sys.argv[1:]))
