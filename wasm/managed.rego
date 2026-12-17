package mcp.wasi

# Grant both guest and direct calls to a single tool. Remove the mcp_proxy
# rules to make the same tool callable only through JavaScript.
default allow := false

allow if { input.capability in {"list_executions", "get_execution", "get_execution_output"} }

allow if { input.capability == "run_js" }

allow if {
    input.capability == "mcp_tools"
    input.operation == "list_servers"
}

allow if {
    input.capability == "mcp_tools"
    input.operation == "list_tools"
    input.server_name == "east"
}

allow if {
    input.capability == "mcp_tools"
    input.operation == "mcp_call_tool"
    input.server == "east"
    input.tool == "search"
}

allow if {
    input.capability == "mcp_proxy"
    input.surface == "mcp"
    input.server == "east"
    input.method == "tools/list"
    object.get(input, "name", "search") == "search"
}

allow if {
    input.capability == "mcp_proxy"
    input.surface == "mcp"
    input.server == "east"
    input.method == "tools/call"
    input.name == "search"
}
