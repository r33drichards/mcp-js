package mcp.tools

import rego.v1

default allow := false

allow if {
    input.operation == "list_servers"
}

allow if {
    input.operation == "list_tools"
    input.server_name in {"", "tools"}
}

allow if {
    input.operation == "mcp_call_tool"
    [input.server, input.tool] in {["tools", "run_js"], ["python", "framework_probe"]}
}
